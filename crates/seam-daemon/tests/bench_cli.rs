//! Exercise the headless benchmark against an authenticated loopback peer.

use std::process::Command;

use seam_daemon::{space::create_owner_space, BenchReport, HostInfo, Os};
use seam_net::{NetConfig, NetNode, NodeIdentity};
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bench_by_peer_name_reports_udp_bandwidth() {
    let host = HostInfo {
        id: Uuid::new_v4(),
        name: "BenchPeer".into(),
        os: Os::Windows,
        displays: Vec::new(),
    };
    let identity = NodeIdentity::generate();
    let (code, _, membership) = create_owner_space(&host, "Bench".into(), None, &identity);
    let mut config = NetConfig::new(host, identity, membership);
    config.bind_addr = Some("127.0.0.1:0".parse().unwrap());
    config.enable_mdns = false;
    config.port = 0;
    let (node, _events) = NetNode::start(config).await.unwrap();
    let addr = node.local_addr().to_string();
    let dir = std::env::temp_dir().join(format!("seam-cli-bench-{}", Uuid::new_v4()));
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_seam-cli"))
            .arg("--config-dir")
            .arg(&dir)
            .args(args)
            .env_remove("SEAM_PASSWORD")
            .env("RUST_LOG", "info")
            .output()
            .unwrap()
    };
    let join = cli(&["join", &code, "--connect", &addr]);
    let bench = cli(&[
        "bench",
        "--peer",
        "BenchPeer",
        "--connect",
        &addr,
        "--duration",
        "1",
        "--json",
    ]);
    node.shutdown();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(
        join.status.success(),
        "{}",
        String::from_utf8_lossy(&join.stderr)
    );
    assert!(
        bench.status.success(),
        "{}",
        String::from_utf8_lossy(&bench.stderr)
    );
    let report: BenchReport = serde_json::from_slice(&bench.stdout).unwrap();
    assert_eq!(report.transport, "udp");
    assert!(report.received > 0 && report.rtt.samples > 0);
    assert!(report.tx_packets_per_sec > 0.0 && report.rx_packets_per_sec > 0.0);
    assert!(report.tx_bytes_per_sec > 0.0 && report.rx_bytes_per_sec > 0.0);
}
