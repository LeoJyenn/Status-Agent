//! End-to-end control receipt test. Only a disposable copy of the test binary
//! can pass the fixture guards. No host services or real installations involved.
use super::*;
use std::{env, fs};

#[test]
fn disposable_install() {
    let root = env::temp_dir().join(format!(
        "status-agent-remote-fixture-{}",
        std::process::id()
    ));
    fs::create_dir(&root).unwrap();
    let fixture = root.join("disposable-test-binary");
    fs::copy(env::current_exe().unwrap(), &fixture).unwrap();
    let result = std::process::Command::new(&fixture)
        .current_dir(&root)
        .args([
            "--exact",
            "probes::uninstall::fixture::run_copy",
            "--nocapture",
        ])
        .env("STATUS_TEST_DISPOSABLE", "1")
        .status()
        .unwrap();
    assert!(result.success());
    assert!(!fixture.exists());
    assert!(!root.join("config.json").exists());
    assert!(!root.join("install.json").exists());
    assert_eq!(fs::read(root.join("unrelated")).unwrap(), b"keep");
    fs::remove_file(root.join("unrelated")).unwrap();
    fs::remove_dir(root).unwrap();
}

#[tokio::test]
async fn run_copy() {
    if env::var("STATUS_TEST_DISPOSABLE").as_deref() != Ok("1") {
        return;
    }
    let root = env::current_dir().unwrap();
    assert_eq!(
        root.parent().unwrap(),
        env::temp_dir().canonicalize().unwrap()
    );
    assert!(root
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("status-agent-remote-fixture-"));
    let executable = env::current_exe().unwrap();
    assert_eq!(executable, root.join("disposable-test-binary"));
    let mut cfg = crate::config::test_config();
    cfg.config_path = root.join("config.json");
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert = certificate.serialize_der().unwrap();
    let server = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.clone().into()],
            rustls::pki_types::PrivateKeyDer::try_from(certificate.serialize_private_key_der())
                .unwrap(),
        )
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    cfg.endpoint = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_der(&cert).unwrap())
        .build()
        .unwrap();
    fs::write("unrelated", b"keep").unwrap();
    fs::write(
        &cfg.config_path,
        serde_json::json!({"endpoint":cfg.endpoint,"token":cfg.token}).to_string(),
    )
    .unwrap();
    let mut record = serde_json::json!({"schema":1,"executable":executable,"config":cfg.config_path,"manager":"manual","service_name":"test-agent","scope":"user","mode":"manual"});
    fs::write("install.json", record.to_string()).unwrap();
    let advertised = || {
        crate::rpc::protocol::build_basic_report(&Default::default(), "http", &cfg)
            .unwrap()
            .params["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|val| val == "uninstall_v1")
    };
    assert!(!advertised());
    fs::write(".status-agent-managed", "test-agent:\n").unwrap();
    assert!(advertised());
    record["manager"] = "docker".into();
    fs::write("install.json", record.to_string()).unwrap();
    assert!(!advertised());
    record["manager"] = "manual".into();
    fs::write("install.json", record.to_string()).unwrap();
    for i in 0..3 {
        let mut other = cfg.clone();
        match i {
            0 => other.allow_commands = false,
            1 => other.insecure = true,
            _ => other.token.push('x'),
        }
        assert!(!remote::available(&other));
    }
    let tls = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server));
    let url = job_urls(&cfg).unwrap().2;
    let cmd = Command {
        id: "fixture".into(),
        action: Action::Uninstall,
        lease_token: "unit-test".into(),
    };
    for duplicate in [true, false] {
        let responder = async {
            let (sock, _) = listener.accept().await.unwrap();
            let mut stream = tls.accept(sock).await.unwrap();
            let mut buf = Vec::new();
            loop {
                let n = stream.read_buf(&mut buf).await.unwrap();
                assert!(n > 0 && buf.len() < 8192);
                if let Some(index) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    if let Ok(value) = serde_json::from_slice::<Value>(&buf[index + 4..]) {
                        assert_eq!(value["ok"], true);
                        assert_eq!(value["lease_token"], "unit-test");
                        assert_eq!(value["id"], "fixture");
                        break;
                    }
                }
            }
            assert!(executable.exists() && cfg.config_path.exists());
            let body = serde_json::json!({"ok":true,"duplicate":duplicate}).to_string();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        };
        let (tx, mut rx) = mpsc::channel(1);
        let (sx, mut signals) = mpsc::channel(1);
        let receive = async move {
            if !duplicate {
                let Some(Signal::Exit(receipt)) = signals.recv().await else {
                    panic!("expected exit");
                };
                receipt.await.unwrap();
                drop(signals);
            } else {
                assert!(signals.recv().await.is_none());
            }
        };
        let request = async {
            run(&cfg, &cmd, &client, &url, &tx, &sx).await;
            drop(sx);
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(receive, responder, request);
        })
        .await
        .unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(cfg.config_path.exists(), duplicate);
        assert_eq!(executable.exists(), duplicate);
    }
}
