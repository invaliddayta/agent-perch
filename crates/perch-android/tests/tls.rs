//! The engine's HTTPS path: a rustls server on 127.0.0.1 with a throwaway certificate (made by
//! the `openssl` CLI of the dev shell). Trusted root → JSON over TLS (chunked and sized bodies);
//! the default webpki roots → refused (an SSLException, never plaintext fallback).

use perch_android::http::{Http, Request, tls_with_roots};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;

fn openssl(args: &[&str]) {
    let st = Command::new("openssl")
        .args(args)
        .status()
        .expect("openssl CLI (in the dev shell)");
    assert!(st.success(), "openssl {args:?}");
}

/// A throwaway CA and a localhost leaf it signed: (CA DER, leaf DER, leaf key PKCS#8 DER).
fn cert(dir: &std::path::Path) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let d = |n: &str| dir.join(n).to_string_lossy().into_owned();
    let (cak, cap, kp, csrp) = (d("ca.key"), d("ca.pem"), d("k.pem"), d("leaf.csr"));
    let ec = [
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
    ];
    let mut ca = vec!["req", "-x509"];
    ca.extend(ec);
    ca.extend([
        "-keyout",
        &cak,
        "-out",
        &cap,
        "-subj",
        "/CN=perch test CA",
        "-days",
        "1",
    ]);
    openssl(&ca);
    let mut csr = vec!["req"];
    csr.extend(ec);
    csr.extend(["-keyout", &kp, "-out", &csrp, "-subj", "/CN=localhost"]);
    openssl(&csr);
    std::fs::write(
        d("ext.cnf"),
        "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\n",
    )
    .unwrap();
    openssl(&[
        "x509",
        "-req",
        "-in",
        &d("leaf.csr"),
        "-CA",
        &d("ca.pem"),
        "-CAkey",
        &d("ca.key"),
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        &d("ext.cnf"),
        "-out",
        &d("c.pem"),
    ]);
    openssl(&[
        "x509",
        "-in",
        &d("ca.pem"),
        "-outform",
        "DER",
        "-out",
        &d("ca.der"),
    ]);
    openssl(&[
        "x509",
        "-in",
        &d("c.pem"),
        "-outform",
        "DER",
        "-out",
        &d("c.der"),
    ]);
    openssl(&[
        "pkcs8",
        "-topk8",
        "-nocrypt",
        "-in",
        &d("k.pem"),
        "-outform",
        "DER",
        "-out",
        &d("k.der"),
    ]);
    (
        std::fs::read(d("ca.der")).unwrap(),
        std::fs::read(d("c.der")).unwrap(),
        std::fs::read(d("k.der")).unwrap(),
    )
}

fn serve(cert: Vec<u8>, key: Vec<u8>) -> u16 {
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(cert)],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
    )
    .unwrap();
    let cfg = Arc::new(cfg);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for (n, c) in l.incoming().enumerate() {
            let Ok(c) = c else { continue };
            let cfg = cfg.clone();
            std::thread::spawn(move || {
                let conn = rustls::ServerConnection::new(cfg).unwrap();
                let mut s = rustls::StreamOwned::new(conn, c);
                let mut r = BufReader::new(&mut s);
                let mut line = String::new();
                loop {
                    line.clear();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let body = if n % 2 == 0 {
                    "HTTP/1.1 200 OK\r\ncontent-length: 12\r\n\r\n{\"tls\":true}".to_string()
                } else {
                    "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\n{\"tls\r\n7\r\n\":true}\r\n0\r\n\r\n".to_string()
                };
                let _ = s.write_all(body.as_bytes());
                let _ = s.flush();
                s.conn.send_close_notify();
                let _ = s.flush();
            });
        }
    });
    port
}

#[test]
fn https_with_a_trusted_root_and_refusal_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let (ca, c, k) = cert(dir.path());
    let port = serve(c, k);
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(ca)).unwrap();
    let http = Http::with_tls(tls_with_roots(roots));
    for host in ["localhost", "127.0.0.1", "localhost"] {
        let url = format!("https://{host}:{port}/api/x");
        let resp = http.send(&Request::new("GET", &url, 5000), None).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.bytes(1000).unwrap(), b"{\"tls\":true}");
    }
    // Mozilla's roots do not know this certificate.
    let url = format!("https://localhost:{port}/api/x");
    let err = Http::default()
        .send(&Request::new("GET", &url, 5000), None)
        .err()
        .expect("refused");
    assert_eq!(err.kind, "SSLException", "{err:?}");
}
