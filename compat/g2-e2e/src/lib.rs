//! G2 gate harness: socket-level wire compatibility between the frozen v1.1.0
//! protocol (`tailnet-desk-protocol-v110`, byte-identical snapshot of
//! `crates/protocol` at d38a60135b9971d2d8de2bdbe3c987705ed9f211) and the
//! current v1.2 protocol crate.
//!
//! The `v110` module reproduces, verbatim, the negotiation rules shipped in
//! v1.1.0 (`crates/service/src/host_worker/mod.rs` and
//! `src-tauri/src/transport.rs` at d38a601). The `v12` module holds the v1.2
//! reference policy that the product crates are asserted against in their own
//! unit tests.

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

pub use tailnet_desk_protocol as new;
pub use tailnet_desk_protocol_v110 as old;

/// 12-byte TNDK frame header length (identical in both versions).
pub const HEADER: usize = 12;

/// Reads one complete TNDK frame (header + payload) from the socket.
pub async fn read_frame(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut header = [0u8; HEADER];
    stream.read_exact(&mut header).await?;
    let len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if len > 64 * 1024 * 1024 {
        return Err(std::io::Error::other("frame too large"));
    }
    let mut frame = header.to_vec();
    frame.resize(HEADER + len, 0);
    stream.read_exact(&mut frame[HEADER..]).await?;
    Ok(frame)
}

/// Returns the frame kind byte (`2` == video).
pub fn frame_kind(frame: &[u8]) -> u8 {
    frame[6]
}

pub async fn write_bytes(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    stream.write_all(bytes).await?;
    stream.flush().await
}

/// Frozen v1.1.0 negotiation rules (d38a601).
pub mod v110 {
    use super::old::*;

    /// `src-tauri/src/transport.rs::extensions()` @ d38a601.
    pub fn viewer_extensions() -> Vec<String> {
        [
            EXT_MULTI_MONITOR_STREAM,
            EXT_QUICK_ACTION_CHORD,
            EXT_FILE_TRANSFER,
            EXT_CLIPBOARD_IMAGE,
            EXT_CLIPBOARD_SYNC,
            EXT_SESSION_RESUME,
            EXT_DESKTOP_STATE,
            EXT_VIRTUAL_DISPLAY,
        ]
        .into_iter()
        .map(String::from)
        .collect()
    }

    /// `src-tauri/src/transport.rs::extra_extensions()` @ d38a601.
    pub fn viewer_extra_extensions() -> Vec<String> {
        vec![
            EXT_REMEMBER_DEVICE.into(),
            EXT_MOVE_WINDOW.into(),
            EXT_MOVE_FOREGROUND_WINDOW.into(),
            EXT_HOST_FILE_PICKER.into(),
            EXT_REMOTE_FILE_REVEAL.into(),
            EXT_DISPLAY_MODE.into(),
            EXT_HOST_CURTAIN.into(),
            EXT_HOST_PRIVACY_PAUSE.into(),
        ]
    }

    fn negotiated_extensions(offered: &[String]) -> Vec<String> {
        let mut result: Vec<_> = viewer_extensions()
            .into_iter()
            .filter(|e| offered.contains(e))
            .collect();
        if !result.iter().any(|e| e == EXT_DESKTOP_STATE)
            || !result.iter().any(|e| e == EXT_MULTI_MONITOR_STREAM)
        {
            result.retain(|e| e != EXT_VIRTUAL_DISPLAY);
        }
        result
    }

    /// `src-tauri/src/transport.rs::negotiate()` @ d38a601.
    pub fn viewer_negotiate(offered: &[String], extra: &[String]) -> Vec<String> {
        let mut selected = negotiated_extensions(offered);
        let mut extras = viewer_extra_extensions();
        extras.retain(|e| extra.contains(e));
        restrict_window_move_extensions(&selected, &mut extras);
        restrict_file_extensions(&selected, &mut extras);
        let has = |name: &str| selected.iter().any(|e| e == name);
        extras.retain(|e| match e.as_str() {
            EXT_DISPLAY_MODE => {
                has(EXT_DESKTOP_STATE) && has(EXT_MULTI_MONITOR_STREAM) && has(EXT_VIRTUAL_DISPLAY)
            }
            EXT_HOST_CURTAIN | EXT_HOST_PRIVACY_PAUSE => has(EXT_DESKTOP_STATE),
            _ => true,
        });
        selected.extend(extras);
        selected
    }

    /// `src-tauri/src/transport.rs::split_extensions()` @ d38a601.
    pub fn viewer_split(selected: &[String]) -> (Vec<String>, Vec<String>) {
        let extra = viewer_extra_extensions();
        selected
            .iter()
            .cloned()
            .partition(|name| !extra.contains(name))
    }

    const HOST_SUPPORTED_EXTRA: &[&str] = &[
        EXT_REMEMBER_DEVICE,
        EXT_DISPLAY_MODE,
        EXT_HOST_CURTAIN,
        EXT_HOST_PRIVACY_PAUSE,
        EXT_MOVE_WINDOW,
        EXT_MOVE_FOREGROUND_WINDOW,
        EXT_HOST_FILE_PICKER,
        EXT_REMOTE_FILE_REVEAL,
    ];

    const HOST_SUPPORTED: &[&str] = &[
        EXT_MULTI_MONITOR_STREAM,
        EXT_DESKTOP_STATE,
        EXT_VIRTUAL_DISPLAY,
        EXT_SESSION_RESUME,
        EXT_CLIPBOARD_SYNC,
        EXT_CLIPBOARD_IMAGE,
        EXT_FILE_TRANSFER,
        EXT_QUICK_ACTION_CHORD,
    ];

    /// `crates/service/src/host_worker/mod.rs::negotiate_extensions()` @ d38a601.
    pub fn host_negotiate_extensions(offered: &[String]) -> Vec<String> {
        let mut selected: Vec<String> = HOST_SUPPORTED
            .iter()
            .filter(|&&ext| offered.iter().any(|o| o == ext))
            .map(|&ext| ext.to_owned())
            .collect();
        if !selected.iter().any(|e| e == EXT_DESKTOP_STATE)
            || !selected.iter().any(|e| e == EXT_MULTI_MONITOR_STREAM)
        {
            selected.retain(|e| e != EXT_VIRTUAL_DISPLAY);
        }
        selected
    }

    /// `crates/service/src/host_worker/mod.rs::negotiate_extra()` @ d38a601.
    pub fn host_negotiate_extra(selected: &[String], extra_extensions: &[String]) -> Vec<String> {
        let mut extra: Vec<String> = HOST_SUPPORTED_EXTRA
            .iter()
            .filter(|&&ext| extra_extensions.iter().any(|e| e == ext))
            .map(|&ext| ext.to_owned())
            .collect();
        restrict_window_move_extensions(selected, &mut extra);
        restrict_file_extensions(selected, &mut extra);
        let has = |name: &str| selected.iter().any(|e| e == name);
        extra.retain(|e| match e.as_str() {
            EXT_DISPLAY_MODE => {
                has(EXT_DESKTOP_STATE) && has(EXT_MULTI_MONITOR_STREAM) && has(EXT_VIRTUAL_DISPLAY)
            }
            EXT_HOST_CURTAIN | EXT_HOST_PRIVACY_PAUSE => has(EXT_DESKTOP_STATE),
            _ => true,
        });
        extra
    }
}

/// v1.2 reference policy (product crates assert equality against this).
pub mod v12 {
    use super::new::*;

    pub const HOST_SUPPORTED: &[&str] = &[
        EXT_MULTI_MONITOR_STREAM,
        EXT_DESKTOP_STATE,
        EXT_VIRTUAL_DISPLAY,
        EXT_SESSION_RESUME,
        EXT_CLIPBOARD_SYNC,
        EXT_CLIPBOARD_IMAGE,
        EXT_FILE_TRANSFER,
        EXT_QUICK_ACTION_CHORD,
    ];

    pub const HOST_SUPPORTED_EXTRA: &[&str] = &[
        EXT_REMEMBER_DEVICE,
        EXT_DISPLAY_MODE,
        EXT_HOST_CURTAIN,
        EXT_HOST_PRIVACY_PAUSE,
        EXT_MOVE_WINDOW,
        EXT_MOVE_FOREGROUND_WINDOW,
        EXT_HOST_FILE_PICKER,
        EXT_REMOTE_FILE_REVEAL,
    ];

    /// v1.2 host: delegates directly to the production `tailnet-desk-service`
    /// Hello negotiation (`negotiate_host_hello_extensions`).
    pub fn host_negotiate(
        offered: &[String],
        extra_offered: &[String],
        viewer_h264: bool,
        hevc_advertisable: bool,
    ) -> (Vec<String>, Vec<String>) {
        let mut caps = vec![
            Capability::DirtyRectBgra,
            Capability::DirtyRectZlib,
            Capability::ClipboardText,
            Capability::MultiMonitor,
        ];
        if viewer_h264 {
            caps.push(Capability::H264AnnexB);
        }
        tailnet_desk_service::negotiate_host_hello_extensions(
            offered,
            extra_offered,
            &caps,
            hevc_advertisable,
        )
    }

    /// v1.2 host negotiation gated by the production runtime `ServiceHostOptions::allow_hevc`
    /// kill switch (`host_hevc_effective`) AND verified GPU capability.
    pub fn host_negotiate_with_options(
        offered: &[String],
        extra_offered: &[String],
        viewer_h264: bool,
        options: &ServiceHostOptions,
        gpu_hevc_verified: bool,
    ) -> (Vec<String>, Vec<String>) {
        let advertisable = tailnet_desk_service::host_hevc_effective(options, gpu_hevc_verified);
        host_negotiate(offered, extra_offered, viewer_h264, advertisable)
    }

    /// v1.2 viewer base list (8/8, unchanged from v1.1.0).
    pub fn viewer_extensions() -> Vec<String> {
        [
            EXT_MULTI_MONITOR_STREAM,
            EXT_QUICK_ACTION_CHORD,
            EXT_FILE_TRANSFER,
            EXT_CLIPBOARD_IMAGE,
            EXT_CLIPBOARD_SYNC,
            EXT_SESSION_RESUME,
            EXT_DESKTOP_STATE,
            EXT_VIRTUAL_DISPLAY,
        ]
        .into_iter()
        .map(String::from)
        .collect()
    }

    /// v1.2 viewer extra list: v1.1 extras + `videoHevc` when WebCodecs HEVC works.
    pub fn viewer_extra_extensions(hevc_supported: bool) -> Vec<String> {
        let mut extra: Vec<String> = vec![
            EXT_REMEMBER_DEVICE.into(),
            EXT_MOVE_WINDOW.into(),
            EXT_MOVE_FOREGROUND_WINDOW.into(),
            EXT_HOST_FILE_PICKER.into(),
            EXT_REMOTE_FILE_REVEAL.into(),
            EXT_DISPLAY_MODE.into(),
            EXT_HOST_CURTAIN.into(),
            EXT_HOST_PRIVACY_PAUSE.into(),
        ];
        if hevc_supported {
            extra.push(EXT_VIDEO_HEVC.into());
        }
        extra
    }

    /// v1.2 viewer: keep only host-acknowledged items it advertised itself.
    pub fn viewer_accept(
        offered_base: &[String],
        offered_extra: &[String],
        advertised_extra: &[String],
    ) -> (Vec<String>, Vec<String>) {
        let base: Vec<String> = offered_base
            .iter()
            .filter(|e| viewer_extensions().contains(e))
            .cloned()
            .collect();
        let mut extra: Vec<String> = offered_extra
            .iter()
            .filter(|e| advertised_extra.contains(e) && is_extra_extension(e))
            .cloned()
            .collect();
        restrict_media_extensions(&base, &mut extra);
        (base, extra)
    }
}
