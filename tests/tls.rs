//! HTTPS with an internal CA: bundled webpki roots plus the OS store, and an
//! extra PEM bundle from `--ca-cert`, `$MCP2CLI_CA_CERT`, or `ca_cert`.

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::thread;

struct TestCa {
    ca_pem: String,
    server: Arc<ServerConfig>,
}

fn test_ca() -> TestCa {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "mcp2cli test CA");
    ca_params.key_usages.push(KeyUsagePurpose::KeyCertSign);
    ca_params.key_usages.push(KeyUsagePurpose::CrlSign);
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca_params.clone().self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let mut leaf = CertificateParams::new(vec!["127.0.0.1".into(), "localhost".into()]).unwrap();
    leaf.distinguished_name
        .push(DnType::CommonName, "127.0.0.1");
    leaf.extended_key_usages
        .push(ExtendedKeyUsagePurpose::ServerAuth);
    leaf.key_usages.push(KeyUsagePurpose::DigitalSignature);
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();

    let certs = vec![CertificateDer::from(leaf_cert.der().to_vec())];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    let provider = rustls::crypto::ring::default_provider();
    let mut server = ServerConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    server.alpn_protocols = vec![b"http/1.1".to_vec()];

    TestCa {
        ca_pem: ca_cert.pem(),
        server: Arc::new(server),
    }
}

fn start_https(config: Arc<ServerConfig>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let config = config.clone();
            thread::spawn(move || {
                let _ = serve_conn(stream, config);
            });
        }
    });
    format!("https://{addr}/mcp")
}

fn serve_conn(stream: TcpStream, config: Arc<ServerConfig>) -> std::io::Result<()> {
    let conn = ServerConnection::new(config).map_err(std::io::Error::other)?;
    let mut tls = StreamOwned::new(conn, stream);
    loop {
        let Some(req) = read_http(&mut tls)? else {
            return Ok(());
        };
        if req.method == "GET" || req.method == "DELETE" {
            write_http(&mut tls, "405 Method Not Allowed", "")?;
            continue;
        }
        let msg: serde_json::Value =
            serde_json::from_slice(&req.body).unwrap_or(serde_json::Value::Null);
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let id = msg.get("id").cloned();
        if id.is_none() {
            // notification
            write_http(&mut tls, "202 Accepted", "")?;
            continue;
        }
        let id = id.unwrap();
        let result = match method {
            "initialize" => serde_json::json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "tls-mock", "version": "0"}
            }),
            "tools/list" => serde_json::json!({
                "tools": [{
                    "name": "ping",
                    "description": "ping",
                    "inputSchema": {"type": "object", "properties": {}}
                }]
            }),
            _ => serde_json::json!({}),
        };
        let body = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
        write_http_json(&mut tls, &body)?;
    }
}

struct HttpReq {
    method: String,
    body: Vec<u8>,
}

fn read_http(stream: &mut impl Read) -> std::io::Result<Option<HttpReq>> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_headers_end(&buf) {
            break pos;
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::other("eof in headers"));
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = headers.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let method = request_line
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string();
    let mut len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < len {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    Ok(Some(HttpReq { method, body }))
}

fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn write_http(stream: &mut impl Write, status: &str, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn write_http_json(stream: &mut impl Write, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

struct Env {
    dir: PathBuf,
}

impl Env {
    fn new(name: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("mcp2cli-tls-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Env { dir }
    }
    fn path(&self, p: &str) -> PathBuf {
        self.dir.join(p)
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mcp2cli"));
        c.args(args)
            .current_dir(&self.dir)
            .env("MCP2CLI_CONFIG", self.path("servers.toml"))
            .env("MCP2CLI_CREDENTIALS", self.path("credentials.toml"))
            .env("MCP2CLI_STATE_DIR", self.path("state"))
            .env("MCP2CLI_CACHE_DIR", self.path("cache"))
            .env("MCP2CLI_NO_UPDATE_CHECK", "1")
            .env_remove("MCP2CLI_CA_CERT")
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR")
            .env_remove("MCP2CLI_PROFILE");
        c
    }
}

fn combined(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn write_ca(path: &Path, pem: &str) {
    std::fs::write(path, pem).unwrap();
}

#[test]
fn internal_ca_is_required_and_honoured() {
    let ca = test_ca();
    let url = start_https(ca.server.clone());
    let env = Env::new("bundle");
    let ca_path = env.path("internal-ca.pem");
    write_ca(&ca_path, &ca.ca_pem);

    // Without the internal CA the handshake must fail, with a hint.
    let o = env.cmd(&["--http", &url, "tools"]).output().unwrap();
    let text = combined(&o);
    assert!(!o.status.success(), "expected TLS failure, got:\n{text}");
    assert!(
        text.to_ascii_lowercase().contains("certificate")
            || text.to_ascii_lowercase().contains("tls"),
        "{text}"
    );
    assert!(
        text.contains("--ca-cert"),
        "missing internal-CA hint:\n{text}"
    );

    // CLI flag.
    let o = env
        .cmd(&[
            "--ca-cert",
            ca_path.to_str().unwrap(),
            "--http",
            &url,
            "tools",
        ])
        .output()
        .unwrap();
    let text = combined(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("ping"), "{text}");

    // Environment variable.
    let o = env
        .cmd(&["--http", &url, "tools"])
        .env("MCP2CLI_CA_CERT", &ca_path)
        .output()
        .unwrap();
    let text = combined(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("ping"), "{text}");

    // Per-server ca_cert in servers.toml.
    std::fs::write(
        env.path("servers.toml"),
        format!(
            "[servers.internal]\nhttp = \"{url}\"\nca_cert = \"{}\"\n",
            ca_path.display()
        ),
    )
    .unwrap();
    let o = env.cmd(&["-s", "internal", "tools"]).output().unwrap();
    let text = combined(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("ping"), "{text}");

    // OS trust via SSL_CERT_FILE (rustls-native-certs honours it on every platform).
    let o = env
        .cmd(&["--http", &url, "tools"])
        .env("SSL_CERT_FILE", &ca_path)
        .output()
        .unwrap();
    let text = combined(&o);
    assert!(
        o.status.success(),
        "SSL_CERT_FILE should trust the CA:\n{text}"
    );
    assert!(text.contains("ping"), "{text}");
}

#[test]
fn doctor_reports_tls_trust() {
    let ca = test_ca();
    let url = start_https(ca.server.clone());
    let env = Env::new("doctor");
    let ca_path = env.path("internal-ca.pem");
    write_ca(&ca_path, &ca.ca_pem);
    std::fs::write(
        env.path("servers.toml"),
        format!(
            "[servers.internal]\nhttp = \"{url}\"\nca_cert = \"{}\"\n",
            ca_path.display()
        ),
    )
    .unwrap();

    let o = env
        .cmd(&["doctor", "-s", "internal", "--no-update-check"])
        .output()
        .unwrap();
    let text = combined(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("bundled Mozilla roots"), "{text}");
    assert!(text.contains("OS trust store"), "{text}");
    assert!(text.contains("extra CA"), "{text}");
    assert!(text.contains("internal-ca.pem"), "{text}");
}

#[test]
fn missing_ca_file_is_a_clear_error() {
    let env = Env::new("missing");
    let missing = env.path("no-such-ca.pem");
    let o = env
        .cmd(&[
            "--ca-cert",
            missing.to_str().unwrap(),
            "--http",
            "https://127.0.0.1:9/mcp",
            "tools",
        ])
        .output()
        .unwrap();
    let text = combined(&o);
    assert!(!o.status.success(), "{text}");
    assert!(text.contains("cannot read CA certificate"), "{text}");
    assert!(text.contains("--ca-cert"), "{text}");
}
