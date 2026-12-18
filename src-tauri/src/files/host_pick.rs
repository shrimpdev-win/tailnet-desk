//! A return transfer starts with a user gesture in a connected viewer. The
//! host selects a single file in its own desktop. The viewer always initiates
//! the pinned auxiliary connection, even when the bytes travel back to it.
use super::*;
use tailnet_desk_protocol::decode_wire_message;

const PICK_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_OFFER: usize = 4096;

#[tauri::command]
pub(crate) async fn request_host_file(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> R<FileTransferDto> {
    if !window.is_focused().unwrap_or(false) {
        return Err("Focused viewer required".into());
    }
    let target = SendPermit::capture(&app.state::<AppState>(), window.label(), &session_id, false)?;
    let offer = Offer {
        id: random_hex(),
        name: String::new(),
        size: 0,
        token: Zeroizing::default(),
    };
    let job = Job::register(&app, &session_id, offer, Route::Request(&target))?;
    let token = Zeroizing::new(format!("{}{}", random_hex(), random_hex()));
    let dto = job.dto.clone();
    job.emit();
    spawn_receive(job, Incoming::Requested(target, token));
    Ok(dto)
}

fn selection(message: WireMessage, expected: &str) -> R<(Offer, String)> {
    match message {
        WireMessage::FileOffer {
            transfer_id,
            file_name,
            size_bytes,
            sha256_hex,
            token,
        } => {
            let offer = Offer {
                id: transfer_id,
                name: file_name,
                size: size_bytes,
                token: Zeroizing::new(token),
            };
            if offer.id != expected {
                return Err("Invalid file offer metadata".into());
            }
            validate_offer(&offer, &sha256_hex)?;
            Ok((offer, sha256_hex))
        }
        WireMessage::FileCancel {
            transfer_id,
            reason,
        } if transfer_id == expected => Err(safe_reason(&reason).into()),
        _ => Err("Invalid file offer metadata".into()),
    }
}

// Do not surface arbitrary peer strings or paths, including mid-stream errors.
fn safe_reason(reason: &str) -> &'static str {
    match reason {
        "Cancelled" => "Cancelled",
        "Host file unavailable" => "Host file unavailable",
        transfer_reason::BUSY => transfer_reason::BUSY,
        transfer_reason::USER => transfer_reason::USER,
        _ => "Host file picker unavailable",
    }
}

pub(super) fn cancel_reason(wire: &[u8], expected: &str) -> Option<&'static str> {
    if wire.len() > MAX_OFFER {
        return None;
    }
    match decode_wire_message(wire).ok()? {
        (
            WireMessage::FileCancel {
                transfer_id,
                reason,
            },
            used,
        ) if used == wire.len() && transfer_id == expected => Some(safe_reason(&reason)),
        _ => None,
    }
}

async fn read_selection(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    id: &str,
) -> R<(Offer, String)> {
    let bytes = timeout(PICK_TIMEOUT, packet(stream, MAX_OFFER))
        .await
        .map_err(|_| "File transfer timed out")??;
    let (message, _) = decode_wire_message(&bytes).map_err(|_| "Invalid file offer metadata")?;
    selection(message, id)
}

pub(super) async fn request(
    job: &mut Job,
    target: SendPermit,
    token: Zeroizing<String>,
) -> R<(String, TailnetTlsStream)> {
    let gate = job.gate();
    gate.validate(interactive(), Some(&target))?;
    send_control(
        &job.tx,
        WireMessage::HostFilePick {
            transfer_id: job.dto.transfer_id.clone(),
            token: token.to_string(),
        },
    )
    .await?;
    job.offer_sent = true;
    match job.reply().await? {
        Reply::Accepted => {}
        Reply::Failed(reason, diag) => {
            job.dto.diag = diag;
            return Err(reason.into());
        }
        _ => return Err("Invalid file transfer response".into()),
    }
    gate.validate(interactive(), Some(&target))?;
    let mut stream = attach_stream(job, target.clone(), token).await?;
    let (offer, hash) = tokio::select! {
        biased;
        error = revoked(&gate, interactive) => return Err(error),
        result = read_selection(&mut stream, &job.dto.transfer_id) => result?,
    };
    gate.validate(interactive(), Some(&target))?;
    job.dto.file_name = offer.name;
    job.dto.total_bytes = offer.size;
    job.dto.state = "transferring";
    job.emit();
    Ok((hash, stream))
}

// The GUI host has no service supervisor. Check that this is still the
// authorized desktop, connection and display epoch during a long user choice.
async fn revoked(gate: &TransferGate, desktop: impl Fn() -> bool) -> String {
    loop {
        if let Err(error) = gate.check_on(desktop()) {
            return error;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn host_desktop() -> bool {
    tailnet_desk_service::console_desktop() == DesktopKind::Default
}

pub(super) fn admit(
    app: &AppHandle,
    id: &str,
    transfer_id: String,
    token: Zeroizing<String>,
) -> R<()> {
    let offer = Offer {
        id: transfer_id.clone(),
        name: String::new(),
        size: 0,
        token,
    };
    let admission = if host_desktop() {
        Job::register(app, id, offer, Route::Serve)
    } else {
        Err("Transfer permission revoked".into())
    };
    let mut job = match admission {
        Ok(job) => job,
        Err(error) => {
            if let Some(tx) = &app.state::<AppState>().lock()?.session(id)?.sender {
                let _ = tx.try_send(WireMessage::FileAccept {
                    transfer_id,
                    accepted: false,
                    reason: Some(transfer_reason::from_local(&error, false).into()),
                    saved_name: None,
                    diag: None,
                });
            }
            return Ok(());
        }
    };
    tokio::spawn(async move {
        let mut cancel = job.cancel.clone();
        let gate = job.gate();
        let serve = async {
            gate.check_on(host_desktop())?;
            send_control(
                &job.tx,
                WireMessage::FileAccept {
                    transfer_id: transfer_id.clone(),
                    accepted: true,
                    reason: None,
                    saved_name: None,
                    diag: None,
                },
            )
            .await?;
            let Reply::Attached(stream) = job.reply().await? else {
                return Err("Missing file stream".into());
            };
            gate.check_on(host_desktop())?;
            tailnet_desk_service::serve_local_selection(*stream, transfer_id).await
        };
        tokio::select! {
            biased;
            _ = cancel.wait_for(|v| *v) => (),
            _ = revoked(&gate, host_desktop) => (),
            _ = serve => (),
        }
        // This side never owns a received file or a remote filesystem path.
        // Drop removes the short-lived stream reservation without persisting it.
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(id: &str, name: &str) -> WireMessage {
        WireMessage::FileOffer {
            transfer_id: id.into(),
            file_name: name.into(),
            size_bytes: 7,
            sha256_hex: "12".repeat(32),
            token: "34".repeat(32),
        }
    }

    #[test]
    fn rejects_a_mismatched_or_unsafe_selection_and_never_relays_peer_text() {
        assert!(selection(offer("b", "normal.txt"), "a").is_err());
        assert!(selection(offer("a", r"C:\private.txt"), "a").is_err());
        let rejected = WireMessage::FileCancel {
            transfer_id: "a".into(),
            reason: "private information".into(),
        };
        assert_eq!(
            selection(rejected, "a").err().unwrap(),
            "Host file picker unavailable"
        );
    }

    #[tokio::test]
    async fn midstream_cancel_is_safe_and_bound_to_the_requested_transfer() {
        let (mut writer, mut reader) = tokio::io::duplex(MAX_OFFER);
        for (id, reason, error) in [
            ("a", "Host file unavailable", "Host file unavailable"),
            ("a", "private text", "Host file picker unavailable"),
            ("b", "Cancelled", "Invalid file frame"),
        ] {
            write(
                &mut writer,
                WireMessage::FileCancel {
                    transfer_id: id.into(),
                    reason: reason.into(),
                },
            )
            .await
            .unwrap();
            assert_eq!(read_chunk(&mut reader, Some("a")).await.unwrap_err(), error);
        }
    }

    #[tokio::test]
    async fn auxiliary_offer_or_cancel_is_bound_to_the_requested_transfer() {
        let (mut writer, mut reader) = tokio::io::duplex(MAX_OFFER);
        write(&mut writer, offer("a", "질문리스트 10개.txt"))
            .await
            .unwrap();
        let (item, digest) = read_selection(&mut reader, "a").await.unwrap();
        assert_eq!(item.name, "질문리스트 10개.txt");
        assert_eq!(digest.len(), 64);
        write(
            &mut writer,
            WireMessage::FileCancel {
                transfer_id: "a".into(),
                reason: "Cancelled".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            read_selection(&mut reader, "a").await.err().unwrap(),
            "Cancelled"
        );
    }
}
