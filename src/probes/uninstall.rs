//! A destructive action must never use the normal retry/exit-on-timeout path.
//! 卸载不走普通指令的重试和超时退出路径，只有本次租约首次确认成功才开始清理。
use super::*;
use crate::management::uninstall::remote;

fn fresh_ack(status: u16, bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    status == 200 && value["ok"] == true && value["duplicate"] == false
}

async fn accept(client: &reqwest::Client, url: &Url, command: &Command) -> Result<()> {
    let body = ack(
        command,
        "uninstall request accepted; removal is not verified",
    );
    let response = client
        .post(url.clone())
        .json(&body)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = response.status().as_u16();
    let bytes = read_limited(response, 4096).await?;
    anyhow::ensure!(
        fresh_ack(status, &bytes),
        "no fresh uninstall acknowledgement"
    );
    Ok(())
}

/// Runs in the serial polling loop, not a cancellable probe job. No retry on
/// ambiguous delivery. Other work in the same lease batch can be polled again.
pub(super) async fn run(
    cfg: &Config,
    command: &Command,
    client: &reqwest::Client,
    url: &Url,
    results: &mpsc::Sender<PendingCommand>,
    signals: &mpsc::Sender<Signal>,
) {
    if !cfg.allow_commands || command.action != Action::Uninstall {
        return;
    }
    let refuse =
        |message: &'static str| results.send(PendingCommand::report(fail(command, message)));
    let Ok(guard) = crate::updater::INSTALLATION_LOCK.try_lock() else {
        let _ = refuse("uninstall refused: another installation operation is running").await;
        return;
    };
    let local = cfg.clone();
    if url.scheme() != "https"
        || !matches!(
            tokio::task::spawn_blocking(move || remote::preflight(&local)).await,
            Ok(Ok(()))
        )
    {
        let _ =
            refuse("uninstall refused: check installation ownership, HTTPS and permissions").await;
        return;
    }
    if accept(client, url, command).await.is_err() {
        tracing::warn!("uninstall cancelled: missing, duplicate or stale server acknowledgement");
        return;
    }
    let cfg = cfg.clone();
    let result = tokio::task::spawn_blocking(move || {
        let outcome = remote::execute_confirmed(&cfg);
        (outcome, guard)
    })
    .await;
    let Ok((Ok(()), _guard)) = result else {
        tracing::error!("accepted uninstall could not finish; check the local installation");
        return;
    };
    let (delivered, receipt) = oneshot::channel();
    let _ = delivered.send(());
    let _ = signals.send(Signal::Exit(receipt)).await;
    signals.closed().await;
}

#[cfg(all(test, unix))]
mod fixture;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_first_receipt_is_authoritative() {
        let fresh = br#"{"ok":true,"duplicate":false}"#;
        assert!(fresh_ack(200, fresh));
        for status in [201, 204, 302, 404, 409, 500] {
            assert!(!fresh_ack(status, fresh));
        }
        for body in [
            r#"{"ok":true,"duplicate":true}"#,
            r#"{"ok":true}"#,
            r#"{"ok":false,"duplicate":false}"#,
            r#"{"ok":true,"duplicate":"false"}"#,
            "",
            "<html>",
        ] {
            assert!(!fresh_ack(200, body.as_bytes()));
        }
    }

    #[tokio::test]
    async fn refuses_unmanaged_or_plaintext_without_exit() {
        let mut cfg = crate::config::test_config();
        let (tx, mut results) = mpsc::channel(1);
        let (sx, mut signals) = mpsc::channel(1);
        let cmd = commands::decode_commands(
            br#"{"commands":[{"id":"a","action":"uninstall","lease_token":"l"}]}"#,
        )
        .pop()
        .unwrap();
        assert_eq!(cmd.action, Action::Uninstall);
        let client = reqwest::Client::new();
        let url = Url::parse("http://127.0.0.1/").unwrap();
        for allow in [false, true] {
            cfg.allow_commands = allow;
            run(&cfg, &cmd, &client, &url, &tx, &sx).await;
            if allow {
                assert!(!results.try_recv().unwrap().body.ok);
            }
            assert!(results.try_recv().is_err());
            assert!(signals.try_recv().is_err());
        }
    }
}
