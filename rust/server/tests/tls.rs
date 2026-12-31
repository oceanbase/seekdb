// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgwire::tokio::tokio_rustls::rustls::pki_types::pem::PemObject;
use pgwire::tokio::tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use pgwire::tokio::tokio_rustls::{rustls, TlsConnector};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

const SEEKDB_BIN: &str = env!("CARGO_BIN_EXE_seekdb");
const SSL_REQUEST_CODE: i32 = 80877103;
const CANCEL_REQUEST_CODE: i32 = 80877102;
const PROTOCOL_3_0: i32 = 196608;

struct TestPki {
    _dir: TempDir,
    ca_cert: PathBuf,
    server_cert: PathBuf,
    server_key: PathBuf,
    other_ca_cert: PathBuf,
    other_key: PathBuf,
}

impl TestPki {
    fn generate() -> Self {
        let dir = TempDir::new().expect("create PKI temp dir");
        let root = dir.path();

        let ca_key = root.join("ca.key");
        let ca_cert = root.join("ca.crt");
        let server_key = root.join("server.key");
        let server_csr = root.join("server.csr");
        let server_cert = root.join("server.crt");
        let ext_file = root.join("server.ext");
        let other_ca_key = root.join("other_ca.key");
        let other_ca_cert = root.join("other_ca.crt");
        let other_key = root.join("other.key");

        run_openssl(&[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            ca_key.to_str().unwrap(),
            "-out",
            ca_cert.to_str().unwrap(),
            "-days",
            "2",
            "-subj",
            "/CN=SeekDB Test Root CA",
        ]);

        run_openssl(&[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            server_key.to_str().unwrap(),
            "-out",
            server_csr.to_str().unwrap(),
            "-subj",
            "/CN=localhost",
        ]);

        fs::write(
            &ext_file,
            "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
        )
        .expect("write server.ext");

        run_openssl(&[
            "x509",
            "-req",
            "-in",
            server_csr.to_str().unwrap(),
            "-CA",
            ca_cert.to_str().unwrap(),
            "-CAkey",
            ca_key.to_str().unwrap(),
            "-CAcreateserial",
            "-out",
            server_cert.to_str().unwrap(),
            "-days",
            "2",
            "-extfile",
            ext_file.to_str().unwrap(),
        ]);

        run_openssl(&[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            other_ca_key.to_str().unwrap(),
            "-out",
            other_ca_cert.to_str().unwrap(),
            "-days",
            "2",
            "-subj",
            "/CN=Untrusted Root CA",
        ]);

        run_openssl(&[
            "ecparam",
            "-name",
            "prime256v1",
            "-genkey",
            "-noout",
            "-out",
            other_key.to_str().unwrap(),
        ]);

        #[cfg(unix)]
        {
            set_mode(&server_key, 0o600);
            set_mode(&other_key, 0o600);
        }

        Self {
            _dir: dir,
            ca_cert,
            server_cert,
            server_key,
            other_ca_cert,
            other_key,
        }
    }

    fn client_connector(&self, ca_path: &Path, alpn: Option<&[u8]>) -> TlsConnector {
        let ca_bytes = fs::read(ca_path).expect("read CA cert");
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&ca_bytes) {
            roots
                .add(cert.expect("parse CA cert"))
                .expect("add CA cert to root store");
        }
        let mut config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        if let Some(proto) = alpn {
            config.alpn_protocols = vec![proto.to_vec()];
        }
        TlsConnector::from(Arc::new(config))
    }
}

fn run_openssl(args: &[&str]) {
    let output = Command::new("openssl")
        .args(args)
        .output()
        .expect("run openssl");
    assert!(
        output.status.success(),
        "openssl {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

struct RunningServer {
    _dir: TempDir,
    child: Child,
    port: u16,
}

impl RunningServer {
    fn start(extra_args: &[&str], conf_contents: Option<&str>) -> Self {
        let dir = TempDir::new().expect("create server temp dir");
        if let Some(conf) = conf_contents {
            let etc = dir.path().join("etc");
            fs::create_dir_all(&etc).expect("create etc");
            fs::write(etc.join("seekdb.conf"), conf).expect("write seekdb.conf");
        }
        let mut cmd = Command::new(SEEKDB_BIN);
        cmd.arg("--base-dir")
            .arg(dir.path())
            .arg("--port=0")
            .args(extra_args)
            .env_remove("SEEKDB_ROOT_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn seekdb");
        let stderr = child.stderr.take().expect("capture stderr");
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let mut log = String::new();
        let port = loop {
            line.clear();
            let n = reader.read_line(&mut line).expect("read stderr");
            assert!(n > 0, "seekdb exited before listening:\n{log}");
            log.push_str(&line);
            if let Some(addr) = line.trim().strip_prefix("listening on ") {
                let (_, port_str) = addr.rsplit_once(':').expect("parse address");
                break port_str.parse::<u16>().expect("parse port");
            }
        };
        // Drain remaining stderr in background so the pipe never fills and blocks the server.
        std::thread::spawn(move || {
            let mut sink = String::new();
            while reader.read_line(&mut sink).unwrap_or(0) > 0 {
                sink.clear();
            }
        });
        Self {
            _dir: dir,
            child,
            port,
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn expect_startup_failure(extra_args: &[&str], expected_substring: &str) -> String {
    let dir = TempDir::new().expect("create startup failure dir");
    let start = Instant::now();
    let mut child = Command::new(SEEKDB_BIN)
        .arg("--base-dir")
        .arg(dir.path())
        .arg("--port=0")
        .args(extra_args)
        .env_remove("SEEKDB_ROOT_PASSWORD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn seekdb");
    let deadline = start + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll seekdb") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "seekdb hung for {:?} instead of failing fast for args {extra_args:?}",
                start.elapsed()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert!(
        !status.success(),
        "expected startup failure for args {extra_args:?}, but exited 0:\n{stderr}"
    );
    assert!(
        stderr.contains(expected_substring),
        "expected stderr to contain {expected_substring:?}, got:\n{stderr}"
    );
    let mut diagnostics = stderr;
    let log_dir = dir.path().join("log");
    if let Ok(entries) = fs::read_dir(log_dir) {
        for entry in entries.flatten() {
            if let Ok(contents) = fs::read_to_string(entry.path()) {
                diagnostics.push('\n');
                diagnostics.push_str(&contents);
            }
        }
    }
    diagnostics
}

#[derive(Debug)]
struct BackendMessage {
    tag: u8,
    payload: Vec<u8>,
}

async fn write_ssl_request<S: AsyncWrite + Unpin>(stream: &mut S) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(8);
    buf.extend_from_slice(&8_i32.to_be_bytes());
    buf.extend_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
    stream.write_all(&buf).await?;
    stream.flush().await
}

async fn read_ssl_response<S: AsyncRead + Unpin>(stream: &mut S) -> std::io::Result<u8> {
    let mut byte = [0u8; 1];
    stream.read_exact(&mut byte).await?;
    Ok(byte[0])
}

async fn write_startup<S: AsyncWrite + Unpin>(
    stream: &mut S,
    user: &str,
    database: &str,
) -> std::io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&PROTOCOL_3_0.to_be_bytes());
    body.extend_from_slice(b"user\0");
    body.extend_from_slice(user.as_bytes());
    body.push(0);
    body.extend_from_slice(b"database\0");
    body.extend_from_slice(database.as_bytes());
    body.push(0);
    body.push(0);

    let len = (body.len() + 4) as i32;
    let mut packet = Vec::with_capacity(body.len() + 4);
    packet.extend_from_slice(&len.to_be_bytes());
    packet.extend_from_slice(&body);
    stream.write_all(&packet).await?;
    stream.flush().await
}

async fn write_cancel_request<S: AsyncWrite + Unpin>(
    stream: &mut S,
    pid: i32,
    secret: &[u8],
) -> std::io::Result<()> {
    let len = (12 + secret.len()) as i32;
    let mut buf = Vec::with_capacity(len as usize);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&CANCEL_REQUEST_CODE.to_be_bytes());
    buf.extend_from_slice(&pid.to_be_bytes());
    buf.extend_from_slice(secret);
    stream.write_all(&buf).await?;
    stream.flush().await
}

async fn write_frontend_message<S: AsyncWrite + Unpin>(
    stream: &mut S,
    tag: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let len = (payload.len() + 4) as i32;
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(tag);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(payload);
    stream.write_all(&buf).await?;
    stream.flush().await
}

async fn read_backend_message<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> std::io::Result<BackendMessage> {
    let mut header = [0u8; 5];
    stream.read_exact(&mut header).await?;
    let tag = header[0];
    let len = i32::from_be_bytes(header[1..5].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; len.saturating_sub(4)];
    stream.read_exact(&mut payload).await?;
    Ok(BackendMessage { tag, payload })
}

fn parse_error_fields(payload: &[u8]) -> BTreeMap<u8, String> {
    let mut fields = BTreeMap::new();
    let mut i = 0;
    while i < payload.len() {
        let code = payload[i];
        i += 1;
        if code == 0 {
            break;
        }
        let start = i;
        while i < payload.len() && payload[i] != 0 {
            i += 1;
        }
        let value = String::from_utf8_lossy(&payload[start..i]).into_owned();
        fields.insert(code, value);
        if i < payload.len() {
            i += 1;
        }
    }
    fields
}

fn parse_data_row(payload: &[u8]) -> Vec<Option<String>> {
    let count = i16::from_be_bytes(payload[0..2].try_into().unwrap()) as usize;
    let mut offset = 2;
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        let len = i32::from_be_bytes(payload[offset..offset + 4].try_into().unwrap());
        offset += 4;
        if len < 0 {
            values.push(None);
        } else {
            let len = len as usize;
            let text = String::from_utf8_lossy(&payload[offset..offset + len]).into_owned();
            offset += len;
            values.push(Some(text));
        }
    }
    values
}

async fn finish_startup<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
) -> Result<(i32, Vec<u8>), BTreeMap<u8, String>> {
    write_startup(stream, "root", "test")
        .await
        .expect("write startup");
    let mut pid = 0;
    let mut secret = Vec::new();
    loop {
        let msg = read_backend_message(stream)
            .await
            .expect("read startup reply");
        match msg.tag {
            b'R' => {}
            b'S' => {}
            b'K' => {
                pid = i32::from_be_bytes(msg.payload[0..4].try_into().unwrap());
                secret = msg.payload[4..].to_vec();
            }
            b'Z' => return Ok((pid, secret)),
            b'E' => return Err(parse_error_fields(&msg.payload)),
            other => panic!("unexpected startup backend message tag: {}", other as char),
        }
    }
}

async fn simple_query<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    sql: &str,
) -> Result<Vec<Vec<Option<String>>>, BTreeMap<u8, String>> {
    let mut payload = sql.as_bytes().to_vec();
    payload.push(0);
    write_frontend_message(stream, b'Q', &payload)
        .await
        .expect("send Query");
    let mut rows = Vec::new();
    let mut error = None;
    loop {
        let msg = read_backend_message(stream).await.expect("read query reply");
        match msg.tag {
            b'T' | b'C' | b'N' | b'I' | b'S' => {}
            b'D' => rows.push(parse_data_row(&msg.payload)),
            b'E' => error = Some(parse_error_fields(&msg.payload)),
            b'Z' => {
                return match error {
                    Some(err) => Err(err),
                    None => Ok(rows),
                };
            }
            other => panic!("unexpected query backend message tag: {}", other as char),
        }
    }
}

async fn connect_tls(
    port: u16,
    connector: &TlsConnector,
    server_name: &str,
) -> std::io::Result<pgwire::tokio::tokio_rustls::client::TlsStream<TcpStream>> {
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await?;
    write_ssl_request(&mut tcp).await?;
    let reply = read_ssl_response(&mut tcp).await?;
    assert_eq!(reply, b'S', "expected server to accept SSLRequest");
    let name = ServerName::try_from(server_name.to_owned()).expect("valid ServerName");
    connector.connect(name, tcp).await
}

#[test]
fn startup_rejects_invalid_and_insecure_tls_configurations() {
    let pki = TestPki::generate();
    let scratch = TempDir::new().expect("scratch dir");

    // Partial configuration: cert without key, key without cert, require without cert+key.
    expect_startup_failure(
        &["--ssl-cert-file", pki.server_cert.to_str().unwrap()],
        "ssl_cert_file is configured without ssl_key_file",
    );
    expect_startup_failure(
        &["--ssl-key-file", pki.server_key.to_str().unwrap()],
        "ssl_key_file is configured without ssl_cert_file",
    );
    expect_startup_failure(
        &["--ssl-require"],
        "ssl_require requires both ssl_cert_file and ssl_key_file",
    );

    // Missing files.
    let missing = scratch.path().join("missing.pem");
    expect_startup_failure(
        &[
            "--ssl-cert-file",
            missing.to_str().unwrap(),
            "--ssl-key-file",
            pki.server_key.to_str().unwrap(),
        ],
        "open TLS certificate file",
    );
    expect_startup_failure(
        &[
            "--ssl-cert-file",
            pki.server_cert.to_str().unwrap(),
            "--ssl-key-file",
            missing.to_str().unwrap(),
        ],
        "open TLS private key file",
    );

    // Directory passed as key or certificate.
    expect_startup_failure(
        &[
            "--ssl-cert-file",
            pki.server_cert.to_str().unwrap(),
            "--ssl-key-file",
            scratch.path().to_str().unwrap(),
        ],
        "must be a regular file",
    );
    expect_startup_failure(
        &[
            "--ssl-cert-file",
            scratch.path().to_str().unwrap(),
            "--ssl-key-file",
            pki.server_key.to_str().unwrap(),
        ],
        "must be a regular file",
    );

    // Corrupt / empty PEM files.
    let corrupt_cert = scratch.path().join("corrupt.crt");
    let corrupt_key = scratch.path().join("corrupt.key");
    let empty_file = scratch.path().join("empty.pem");
    fs::write(&corrupt_cert, "not a pem certificate").unwrap();
    fs::write(&corrupt_key, "not a pem key").unwrap();
    fs::write(&empty_file, "").unwrap();
    #[cfg(unix)]
    {
        set_mode(&corrupt_key, 0o600);
        set_mode(&empty_file, 0o600);
    }
    expect_startup_failure(
        &[
            "--ssl-cert-file",
            corrupt_cert.to_str().unwrap(),
            "--ssl-key-file",
            pki.server_key.to_str().unwrap(),
        ],
        "contains no certificates",
    );
    expect_startup_failure(
        &[
            "--ssl-cert-file",
            pki.server_cert.to_str().unwrap(),
            "--ssl-key-file",
            corrupt_key.to_str().unwrap(),
        ],
        "contains no supported unencrypted private key",
    );
    expect_startup_failure(
        &[
            "--ssl-cert-file",
            pki.server_cert.to_str().unwrap(),
            "--ssl-key-file",
            empty_file.to_str().unwrap(),
        ],
        "contains no supported unencrypted private key",
    );

    // Single-line / unterminated PEM private keys must fail without leaking raw
    // key bytes (neither ASCII nor rustls-pki-types Vec<u8> Debug format) to stderr or logs.
    let sentinel = "SENTINEL_PRIVATE_KEY_99421";
    let sentinel_bytes = sentinel
        .as_bytes()
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let single_line_key = scratch.path().join("single_line.key");
    fs::write(
        &single_line_key,
        format!("-----BEGIN PRIVATE KEY-----{sentinel}"),
    )
    .unwrap();
    let unterminated_key = scratch.path().join("unterminated.key");
    fs::write(
        &unterminated_key,
        format!("-----BEGIN PRIVATE KEY-----{sentinel}-----END PRIVATE KEY-----"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        set_mode(&single_line_key, 0o600);
        set_mode(&unterminated_key, 0o600);
    }
    for (bad_key, expected_reason) in [
        (&single_line_key, "malformed PEM section header"),
        (&unterminated_key, "missing PEM section end marker"),
    ] {
        let diagnostics = expect_startup_failure(
            &[
                "--ssl-cert-file",
                pki.server_cert.to_str().unwrap(),
                "--ssl-key-file",
                bad_key.to_str().unwrap(),
            ],
            expected_reason,
        );
        assert!(
            !diagnostics.contains(sentinel) && !diagnostics.contains(&sentinel_bytes),
            "private key sentinel leaked in startup diagnostics:\n{diagnostics}"
        );
    }

    // Mismatched certificate and private key pair.
    expect_startup_failure(
        &[
            "--ssl-cert-file",
            pki.server_cert.to_str().unwrap(),
            "--ssl-key-file",
            pki.other_key.to_str().unwrap(),
        ],
        "load TLS certificate",
    );

    // Unix-specific private-key security checks: group/world permissions and non-blocking FIFO rejection.
    #[cfg(unix)]
    {
        for mode in [0o644_u32, 0o640, 0o604] {
            let bad_key = scratch.path().join(format!("key_{mode:o}.key"));
            fs::copy(&pki.server_key, &bad_key).unwrap();
            set_mode(&bad_key, mode);
            expect_startup_failure(
                &[
                    "--ssl-cert-file",
                    pki.server_cert.to_str().unwrap(),
                    "--ssl-key-file",
                    bad_key.to_str().unwrap(),
                ],
                "has group or world access",
            );
        }

        // Symlink to a world-readable key must also be rejected.
        let bad_target = scratch.path().join("bad_target.key");
        fs::copy(&pki.server_key, &bad_target).unwrap();
        set_mode(&bad_target, 0o644);
        let bad_link = scratch.path().join("bad_link.key");
        std::os::unix::fs::symlink(&bad_target, &bad_link).unwrap();
        expect_startup_failure(
            &[
                "--ssl-cert-file",
                pki.server_cert.to_str().unwrap(),
                "--ssl-key-file",
                bad_link.to_str().unwrap(),
            ],
            "has group or world access",
        );

        // Named pipe (FIFO) as private key and certificate: MUST fail immediately without blocking!
        let key_fifo = scratch.path().join("key.fifo");
        let cert_fifo = scratch.path().join("cert.fifo");
        for fifo in [&key_fifo, &cert_fifo] {
            let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed for {}", fifo.display());
        }
        expect_startup_failure(
            &[
                "--ssl-cert-file",
                pki.server_cert.to_str().unwrap(),
                "--ssl-key-file",
                key_fifo.to_str().unwrap(),
            ],
            "must be a regular file",
        );
        expect_startup_failure(
            &[
                "--ssl-cert-file",
                cert_fifo.to_str().unwrap(),
                "--ssl-key-file",
                pki.server_key.to_str().unwrap(),
            ],
            "must be a regular file",
        );

        // Symlink to a FIFO must also fail immediately without blocking.
        let fifo_link = scratch.path().join("fifo_link.key");
        std::os::unix::fs::symlink(&key_fifo, &fifo_link).unwrap();
        expect_startup_failure(
            &[
                "--ssl-cert-file",
                pki.server_cert.to_str().unwrap(),
                "--ssl-key-file",
                fifo_link.to_str().unwrap(),
            ],
            "must be a regular file",
        );
    }
}

#[test]
fn unconfigured_tls_refuses_ssl_and_preserves_plaintext() {
    let server = RunningServer::start(&[], None);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut tcp = TcpStream::connect(("127.0.0.1", server.port))
            .await
            .expect("connect");
        write_ssl_request(&mut tcp).await.expect("send SSLRequest");
        assert_eq!(read_ssl_response(&mut tcp).await.expect("SSL reply"), b'N');
        finish_startup(&mut tcp).await.expect("plaintext startup");
        assert_eq!(
            simple_query(&mut tcp, "SHOW ssl").await.unwrap(),
            vec![vec![Some("off".to_owned())]]
        );
        assert_eq!(
            simple_query(&mut tcp, "SHOW ssl_require").await.unwrap(),
            vec![vec![Some("off".to_owned())]]
        );
        assert_eq!(
            simple_query(&mut tcp, "SELECT 1").await.unwrap(),
            vec![vec![Some("1".to_owned())]]
        );
        write_frontend_message(&mut tcp, b'X', &[]).await.unwrap();
    });
}

#[test]
fn optional_tls_supports_queries_extended_copy_errors_and_plaintext() {
    let pki = TestPki::generate();
    let conf = format!(
        "ssl_cert_file = \"{}\"\nssl_key_file = \"{}\"\n",
        pki.server_cert.display(),
        pki.server_key.display()
    );
    let server = RunningServer::start(&[], Some(&conf));
    let trusted = pki.client_connector(&pki.ca_cert, None);
    let direct_alpn = pki.client_connector(&pki.ca_cert, Some(b"postgresql"));
    let untrusted = pki.client_connector(&pki.other_ca_cert, None);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        // 1. Standard SSLRequest TLS connection with full verification.
        let mut tls = connect_tls(server.port, &trusted, "localhost")
            .await
            .expect("TLS connect");
        finish_startup(&mut tls).await.expect("TLS startup");

        assert_eq!(
            simple_query(&mut tls, "SHOW ssl").await.unwrap(),
            vec![vec![Some("on".to_owned())]]
        );
        assert_eq!(
            simple_query(&mut tls, "SHOW ssl_require").await.unwrap(),
            vec![vec![Some("off".to_owned())]]
        );
        let set_err = simple_query(&mut tls, "SET ssl_require = on")
            .await
            .unwrap_err();
        assert_eq!(set_err.get(&b'C').map(String::as_str), Some("55P02"));
        assert_eq!(
            simple_query(
                &mut tls,
                "SELECT name, setting, context FROM pg_settings WHERE name LIKE 'ssl%' ORDER BY name",
            )
            .await
            .unwrap(),
            vec![
                vec![Some("ssl".into()), Some("on".into()), Some("internal".into())],
                vec![
                    Some("ssl_cert_file".into()),
                    Some(pki.server_cert.display().to_string()),
                    Some("postmaster".into()),
                ],
                vec![
                    Some("ssl_key_file".into()),
                    Some(pki.server_key.display().to_string()),
                    Some("postmaster".into()),
                ],
                vec![
                    Some("ssl_require".into()),
                    Some("off".into()),
                    Some("postmaster".into()),
                ],
            ]
        );

        // Simple query, DML, and multi-row result streaming over TLS.
        simple_query(&mut tls, "CREATE TABLE tls_items(id INT PRIMARY KEY, label TEXT)")
            .await
            .unwrap();
        simple_query(
            &mut tls,
            "INSERT INTO tls_items VALUES (1, 'alpha'), (2, 'beta')",
        )
        .await
        .unwrap();
        assert_eq!(
            simple_query(&mut tls, "SELECT id, label FROM tls_items ORDER BY id")
                .await
                .unwrap(),
            vec![
                vec![Some("1".into()), Some("alpha".into())],
                vec![Some("2".into()), Some("beta".into())],
            ]
        );

        // ErrorResponse over TLS, followed by recovery on the same connection.
        let err = simple_query(&mut tls, "SELECT 1/0").await.unwrap_err();
        assert_eq!(err.get(&b'C').map(String::as_str), Some("22012"));
        assert_eq!(
            simple_query(&mut tls, "SELECT 99").await.unwrap(),
            vec![vec![Some("99".into())]]
        );

        // Extended query protocol (Parse + Bind + Execute + Sync) over TLS.
        let mut parse_payload = Vec::new();
        parse_payload.extend_from_slice(b"stmt_tls\0");
        parse_payload.extend_from_slice(b"SELECT label FROM tls_items WHERE id = $1\0");
        parse_payload.extend_from_slice(&1_i16.to_be_bytes());
        parse_payload.extend_from_slice(&23_i32.to_be_bytes()); // int4
        write_frontend_message(&mut tls, b'P', &parse_payload)
            .await
            .unwrap();

        let mut bind_payload = Vec::new();
        bind_payload.push(0); // unnamed portal
        bind_payload.extend_from_slice(b"stmt_tls\0");
        bind_payload.extend_from_slice(&0_i16.to_be_bytes()); // parameter formats (text)
        bind_payload.extend_from_slice(&1_i16.to_be_bytes()); // 1 parameter
        bind_payload.extend_from_slice(&1_i32.to_be_bytes()); // len("2")
        bind_payload.extend_from_slice(b"2");
        bind_payload.extend_from_slice(&0_i16.to_be_bytes()); // result formats (text)
        write_frontend_message(&mut tls, b'B', &bind_payload)
            .await
            .unwrap();

        let mut exec_payload = Vec::new();
        exec_payload.push(0); // unnamed portal
        exec_payload.extend_from_slice(&0_i32.to_be_bytes()); // unlimited rows
        write_frontend_message(&mut tls, b'E', &exec_payload)
            .await
            .unwrap();
        write_frontend_message(&mut tls, b'S', &[]).await.unwrap();

        let mut extended_rows = Vec::new();
        let mut saw_parse_complete = false;
        let mut saw_bind_complete = false;
        loop {
            let msg = read_backend_message(&mut tls).await.unwrap();
            match msg.tag {
                b'1' => saw_parse_complete = true,
                b'2' => saw_bind_complete = true,
                b'D' => extended_rows.push(parse_data_row(&msg.payload)),
                b'C' => {}
                b'Z' => break,
                b'E' => panic!("extended query failed: {:?}", parse_error_fields(&msg.payload)),
                other => panic!("unexpected extended message: {}", other as char),
            }
        }
        assert!(saw_parse_complete && saw_bind_complete);
        assert_eq!(extended_rows, vec![vec![Some("beta".into())]]);

        // COPY FROM STDIN over TLS.
        let mut copy_in_q = b"COPY tls_items FROM STDIN".to_vec();
        copy_in_q.push(0);
        write_frontend_message(&mut tls, b'Q', &copy_in_q)
            .await
            .unwrap();
        let copy_in_resp = read_backend_message(&mut tls).await.unwrap();
        assert_eq!(copy_in_resp.tag, b'G', "expected CopyInResponse");
        write_frontend_message(&mut tls, b'd', b"3\tgamma\n4\tdelta\n")
            .await
            .unwrap();
        write_frontend_message(&mut tls, b'c', &[]).await.unwrap();
        let mut saw_copy_in_complete = false;
        loop {
            let msg = read_backend_message(&mut tls).await.unwrap();
            match msg.tag {
                b'C' => saw_copy_in_complete = true,
                b'Z' => break,
                b'E' => panic!("COPY IN failed: {:?}", parse_error_fields(&msg.payload)),
                _ => {}
            }
        }
        assert!(saw_copy_in_complete);

        // COPY TO STDOUT over TLS.
        let mut copy_out_q = b"COPY (SELECT id, label FROM tls_items ORDER BY id) TO STDOUT".to_vec();
        copy_out_q.push(0);
        write_frontend_message(&mut tls, b'Q', &copy_out_q)
            .await
            .unwrap();
        let mut copy_out_bytes = Vec::new();
        let mut saw_copy_out_resp = false;
        let mut saw_copy_done = false;
        loop {
            let msg = read_backend_message(&mut tls).await.unwrap();
            match msg.tag {
                b'H' => saw_copy_out_resp = true,
                b'd' => copy_out_bytes.extend_from_slice(&msg.payload),
                b'c' => saw_copy_done = true,
                b'C' => {}
                b'Z' => break,
                b'E' => panic!("COPY OUT failed: {:?}", parse_error_fields(&msg.payload)),
                other => panic!("unexpected COPY OUT tag: {}", other as char),
            }
        }
        assert!(saw_copy_out_resp && saw_copy_done);
        assert_eq!(
            String::from_utf8(copy_out_bytes).unwrap(),
            "1\talpha\n2\tbeta\n3\tgamma\n4\tdelta\n"
        );
        write_frontend_message(&mut tls, b'X', &[]).await.unwrap();

        // 2. Direct TLS negotiation (PostgreSQL 17 sslnegotiation=direct with ALPN postgresql).
        let tcp = TcpStream::connect(("127.0.0.1", server.port))
            .await
            .unwrap();
        let mut direct_tls = direct_alpn
            .connect(ServerName::try_from("localhost".to_owned()).unwrap(), tcp)
            .await
            .expect("direct TLS handshake with postgresql ALPN");
        finish_startup(&mut direct_tls).await.unwrap();
        assert_eq!(
            simple_query(&mut direct_tls, "SELECT count(*) FROM tls_items")
                .await
                .unwrap(),
            vec![vec![Some("4".into())]]
        );
        write_frontend_message(&mut direct_tls, b'X', &[]).await.unwrap();

        // Direct TLS without ALPN "postgresql" must be rejected cleanly.
        let tcp_no_alpn = TcpStream::connect(("127.0.0.1", server.port))
            .await
            .unwrap();
        if let Ok(mut stream) = trusted
            .connect(ServerName::try_from("localhost".to_owned()).unwrap(), tcp_no_alpn)
            .await
        {
            let _ = write_startup(&mut stream, "root", "test").await;
            let mut probe = [0u8; 16];
            assert!(
                matches!(stream.read(&mut probe).await, Ok(0) | Err(_)),
                "direct TLS without ALPN must be closed by server"
            );
        }

        // 3. Untrusted CA and hostname mismatch fail TLS verification cleanly.
        assert!(
            connect_tls(server.port, &untrusted, "localhost")
                .await
                .is_err(),
            "untrusted CA must fail certificate verification"
        );
        assert!(
            connect_tls(server.port, &trusted, "wrong.example")
                .await
                .is_err(),
            "hostname mismatch must fail certificate verification"
        );

        // 4. Optional TLS mode still allows plaintext connections.
        let mut plain = TcpStream::connect(("127.0.0.1", server.port))
            .await
            .unwrap();
        finish_startup(&mut plain)
            .await
            .expect("plaintext allowed in optional TLS mode");
        assert_eq!(
            simple_query(&mut plain, "SELECT 7").await.unwrap(),
            vec![vec![Some("7".into())]]
        );
        write_frontend_message(&mut plain, b'X', &[]).await.unwrap();
    });
}

#[test]
fn mandatory_tls_rejects_plaintext_handles_broken_handshakes_and_allows_cancel() {
    let pki = TestPki::generate();
    // Verify symlink to a valid 0600 private key works.
    #[cfg(unix)]
    let key_arg = {
        let link = pki._dir.path().join("valid_link.key");
        std::os::unix::fs::symlink(&pki.server_key, &link).unwrap();
        link
    };
    #[cfg(not(unix))]
    let key_arg = pki.server_key.clone();

    let server = RunningServer::start(
        &[
            "--ssl-cert-file",
            pki.server_cert.to_str().unwrap(),
            "--ssl-key-file",
            key_arg.to_str().unwrap(),
            "--ssl-require",
        ],
        None,
    );
    let trusted = pki.client_connector(&pki.ca_cert, None);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        // 1. Plaintext StartupMessage is rejected with FATAL SQLSTATE 28000 and closed cleanly.
        let mut plain = TcpStream::connect(("127.0.0.1", server.port))
            .await
            .unwrap();
        let err = finish_startup(&mut plain)
            .await
            .expect_err("plaintext must be rejected when ssl_require=on");
        assert_eq!(err.get(&b'S').map(String::as_str), Some("FATAL"));
        assert_eq!(err.get(&b'C').map(String::as_str), Some("28000"));
        assert!(
            err.get(&b'M')
                .is_some_and(|m| m.contains("requires TLS encryption")),
            "unexpected error message: {err:?}"
        );
        let mut eof = [0u8; 1];
        assert_eq!(
            plain.read(&mut eof).await.unwrap_or(0),
            0,
            "server must close rejected plaintext connection"
        );

        // 2. Repeated corrupt TLS handshakes fail cleanly without leaking slots or crashing server.
        for _ in 0..8 {
            let mut bad = TcpStream::connect(("127.0.0.1", server.port))
                .await
                .unwrap();
            write_ssl_request(&mut bad).await.unwrap();
            assert_eq!(read_ssl_response(&mut bad).await.unwrap(), b'S');
            bad.write_all(b"NOT_A_VALID_TLS_CLIENT_HELLO\r\n")
                .await
                .unwrap();
            bad.flush().await.unwrap();
            let mut drain = [0u8; 64];
            let _ = bad.read(&mut drain).await;
        }

        // 3. Subsequent valid TLS connection succeeds and reports SHOW ssl / SHOW ssl_require = on.
        let mut tls = connect_tls(server.port, &trusted, "127.0.0.1")
            .await
            .expect("valid TLS connection after corrupt handshakes");
        let (pid, secret) = finish_startup(&mut tls).await.expect("TLS startup");
        assert_eq!(
            simple_query(&mut tls, "SHOW ssl").await.unwrap(),
            vec![vec![Some("on".into())]]
        );
        assert_eq!(
            simple_query(&mut tls, "SHOW ssl_require").await.unwrap(),
            vec![vec![Some("on".into())]]
        );

        // 4. Out-of-band CancelRequest still cancels an active query on a TLS session.
        let mut sleep_query = b"SELECT pg_sleep(10)".to_vec();
        sleep_query.push(0);
        write_frontend_message(&mut tls, b'Q', &sleep_query)
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(150)).await;
        let mut cancel_tcp = TcpStream::connect(("127.0.0.1", server.port))
            .await
            .unwrap();
        write_cancel_request(&mut cancel_tcp, pid, &secret)
            .await
            .unwrap();

        let mut canceled = false;
        loop {
            let msg = read_backend_message(&mut tls).await.unwrap();
            match msg.tag {
                b'E' => {
                    let fields = parse_error_fields(&msg.payload);
                    assert_eq!(fields.get(&b'C').map(String::as_str), Some("57014"));
                    canceled = true;
                }
                b'Z' => break,
                _ => {}
            }
        }
        assert!(canceled, "expected query cancellation SQLSTATE 57014");
        write_frontend_message(&mut tls, b'X', &[]).await.unwrap();
    });
}
