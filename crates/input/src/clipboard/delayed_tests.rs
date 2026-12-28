use super::*;
use std::cell::Cell;
use windows::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    UI::WindowsAndMessaging::{
        CallWindowProcW, SetWindowLongPtrW, GWLP_WNDPROC, WM_RENDERFORMAT, WNDPROC,
    },
};

// GetClipboardData dispatches WM_RENDERFORMAT synchronously to our same-thread owner.
thread_local! {
    static PREVIOUS: Cell<WNDPROC> = const { Cell::new(None) };
    static PENDING: Cell<Option<(u32, Allocation)>> = const { Cell::new(None) };
    static DELIVERED: Cell<Option<u32>> = const { Cell::new(None) };
}

unsafe extern "system" fn render(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg != WM_RENDERFORMAT {
        // SAFETY: Forward the unchanged message to this window's original procedure.
        return unsafe { CallWindowProcW(PREVIOUS.get(), hwnd, msg, wp, lp) };
    }
    let Some((format, data)) = PENDING.take() else {
        return LRESULT(0);
    };
    // SAFETY: The reader already has the clipboard open. Transfer the unlocked block once.
    if wp.0 == format as usize && unsafe { SetClipboardData(format, HANDLE(data.0 .0)) }.is_ok() {
        std::mem::forget(data);
        DELIVERED.set(Some(format));
    }
    LRESULT(0)
}

pub(super) fn rgb_png(pixel: [u8; 3]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&pixel).unwrap();
    writer.finish().unwrap();
    bytes
}

#[test]
fn delayed_png_tracks_render_but_rejects_a_new_copy() {
    let name = "clipboard::tests::delayed_tests::delayed_png_tracks_render_but_rejects_a_new_copy";
    with_a_private_clipboard(name, || {
        let bridge = Win32ClipboardBridge::new();
        assert!(matches!(
            bridge.may_share_at(0),
            Err(InputError::ClipboardBusy)
        ));
        let owner = Owner::new().unwrap();
        let proc = render as *const ();
        // SAFETY: Subclass only our private message-only window on its creating thread.
        let previous = unsafe { SetWindowLongPtrW(owner.0, GWLP_WNDPROC, proc as _) };
        assert_ne!(previous, 0);
        // SAFETY: The pointer-sized previous procedure is passed only to CallWindowProcW.
        let previous: WNDPROC = unsafe { std::mem::transmute(previous) };
        PREVIOUS.set(previous);

        let publish = |format, bytes: &[u8]| {
            let open = Open::acquire(Some(owner.0)).unwrap();
            // SAFETY: This window owns the private clipboard after emptying it.
            unsafe { EmptyClipboard() }.unwrap();
            PENDING.set(Some((format, Allocation::copy(bytes).unwrap())));
            // SAFETY: NULL requests delayed rendering and is also the success return
            // value in this case. Check the advertised format instead of the handle.
            let _ = unsafe { SetClipboardData(format, HANDLE::default()) };
            assert!(open.available(format));
            drop(open);
            clipboard_sequence()
        };
        let pictures = [rgb_png([1, 2, 3]), rgb_png([4, 5, 6])];
        for name in [w!("PNG"), w!("image/png")] {
            let format = registered(name).unwrap();
            let mut last = None;
            for png in &pictures {
                let advertised = publish(format, png);
                if let Some(stale) = last {
                    assert_ne!(advertised, stale);
                    assert!(matches!(
                        bridge.may_share_at(stale),
                        Err(InputError::ClipboardBusy)
                    ));
                    assert!(matches!(
                        bridge.read_clipboard_at(stale),
                        Err(InputError::ClipboardBusy)
                    ));
                    assert_eq!(clipboard_sequence(), advertised);
                }

                assert!(bridge.may_share_at(advertised).unwrap());
                assert_eq!(
                    bridge.read_shared_at(advertised, false).unwrap(),
                    (None, advertised)
                );
                assert_eq!(DELIVERED.get(), None);
                let (payload, rendered) = bridge.read_clipboard_at(advertised).unwrap();
                assert!(PENDING.take().is_none());
                assert_eq!(DELIVERED.take(), Some(format));
                // Some window stations keep the advertised number when rendering.
                // The sender must follow the actual item, not require an increment.
                assert_eq!(rendered, clipboard_sequence());
                let Some(ClipboardPayload::Image(image)) = payload else {
                    panic!("the delayed image was not read");
                };
                assert_eq!((image.width, image.height), (1, 1));
                assert_eq!(&image.png_bytes, png);
                last = Some(rendered);
            }
        }

        // Replace the copy while its first format is being decoded outside the lock.
        // The fallback must not render the new image or report the old codec error.
        let png = registered(w!("PNG")).unwrap();
        let mime = registered(w!("image/png")).unwrap();
        let mut corrupt = pictures[0].clone();
        corrupt[29] ^= 1; // Keep the chunk boundaries intact but break the IHDR checksum.
        let mut seq = publish(png, &corrupt);
        let open = Open::for_sharing(seq).unwrap().unwrap();
        let result = open.image_with(&mut seq, |fmt, snapshot| {
            assert_eq!(fmt, ImageFormat::Png);
            assert_eq!(DELIVERED.take(), Some(png));
            let failed = snapshot.decode();
            assert!(failed.is_err());
            publish(mime, &pictures[0]);
            failed
        });
        assert!(matches!(result, Err(InputError::ClipboardBusy)));
        assert_eq!(DELIVERED.get(), None);
        assert!(PENDING.take().is_some());

        let (_, _, dib) = image::png_to_dib(&pictures[0]).unwrap();
        let advertised = publish(CF_DIB, &dib);
        assert_eq!(
            bridge.read_shared_at(advertised, false).unwrap(),
            (None, advertised)
        );
        assert_eq!(DELIVERED.get(), None);
        assert!(PENDING.take().is_some());

        let advertised = publish(CF_UNICODETEXT, b"o\0k\0\0\0");
        assert!(bridge.may_share_at(advertised).unwrap());
        assert_eq!(DELIVERED.get(), None);
        let (text, rendered) = bridge.read_shared_at(advertised, false).unwrap();
        assert_eq!(DELIVERED.take(), Some(CF_UNICODETEXT));
        assert_eq!(text, Some(ClipboardPayload::Text("ok".into())));
        assert_eq!(rendered, clipboard_sequence());
    });
}
