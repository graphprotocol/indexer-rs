// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! The database settings reach Postgres with libpq's `sslmode` semantics, through
//! the URL that indexer-service and tap-agent connect with.

use std::{path::PathBuf, time::Duration};

use indexer_config::{DatabaseConfig, PostgresSslMode};
use sqlx::{Connection, PgConnection};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{core::ExecCommand, runners::AsyncRunner, ContainerAsync, ImageExt},
};

/// A Debian-based image, which ships the `openssl` command.
const POSTGRES_TAG: &str = "15";

/// Creates two CAs, `ca` and `other-ca`, and two server certificates signed by
/// `ca`: `right` names the host in `$1`, `wrong` names another host.
const MAKE_CERTIFICATES: &str = r#"
set -eu
mkdir /tls && cd /tls
for ca in ca other-ca; do
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
        -subj "/CN=$ca" -keyout "$ca.key" -out "$ca.crt" 2>/dev/null
done
issue() {
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
        -subj "/CN=$1" -keyout "$1.key" -out "$1.csr" 2>/dev/null
    echo "subjectAltName=$2" > "$1.ext"
    openssl x509 -req -in "$1.csr" -CA ca.crt -CAkey ca.key -CAcreateserial -days 1 \
        -extfile "$1.ext" -out "$1.crt" 2>/dev/null
    chown postgres "$1.key" && chmod 600 "$1.key"
}
issue right "$1"
issue wrong DNS:wrong.invalid
"#;

#[derive(Debug, PartialEq)]
enum Outcome {
    Plaintext,
    Encrypted,
    /// The connection failed in TLS negotiation or certificate verification.
    TlsRefused,
}
use Outcome::*;

struct Server {
    container: ContainerAsync<Postgres>,
    host: String,
    port: u16,
    certificates: tempfile::TempDir,
}

impl Server {
    async fn start() -> Self {
        let container = Postgres::default()
            .with_tag(POSTGRES_TAG)
            .start()
            .await
            .expect("start Postgres");
        let host = container.get_host().await.unwrap();
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let san = match host {
            url::Host::Domain(ref name) => format!("DNS:{name}"),
            url::Host::Ipv4(ip) => format!("IP:{ip}"),
            url::Host::Ipv6(ip) => format!("IP:{ip}"),
        };
        exec(&container, ["sh", "-c", MAKE_CERTIFICATES, "sh", &san]).await;

        let certificates = tempfile::tempdir().unwrap();
        let ca = exec(&container, ["cat", "/tls/ca.crt"]).await;
        let other_ca = exec(&container, ["cat", "/tls/other-ca.crt"]).await;
        let path = |name: &str| certificates.path().join(format!("{name}.crt"));
        std::fs::write(path("ca"), &ca).unwrap();
        std::fs::write(path("other-ca"), &other_ca).unwrap();
        // A bundle where the right CA is not the first certificate.
        std::fs::write(path("bundle"), [other_ca, ca].concat()).unwrap();

        Self {
            container,
            host: host.to_string(),
            port,
            certificates,
        }
    }

    /// Turns TLS on with the server certificate `name`, and waits until new
    /// connections use it.
    async fn serve_tls_with(&self, name: &str) {
        let cert_file = format!("/tls/{name}.crt");
        exec(
            &self.container,
            [
                "psql",
                "-U",
                "postgres",
                "-v",
                "ON_ERROR_STOP=1",
                "-c",
                &format!("ALTER SYSTEM SET ssl_cert_file = '{cert_file}'"),
                "-c",
                &format!("ALTER SYSTEM SET ssl_key_file = '/tls/{name}.key'"),
                "-c",
                "ALTER SYSTEM SET ssl = on",
                "-c",
                "SELECT pg_reload_conf()",
            ],
        )
        .await;

        let plaintext = self.config(Some(PostgresSslMode::Disable), None);
        for _ in 0..100 {
            let mut conn =
                PgConnection::connect(plaintext.clone().get_formated_postgres_url().as_str())
                    .await
                    .unwrap();
            let (ssl, current): (String, String) =
                sqlx::query_as("SELECT current_setting('ssl'), current_setting('ssl_cert_file')")
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
            if ssl == "on" && current == cert_file {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("Postgres did not reload to {cert_file}");
    }

    fn ca(&self, name: &str) -> PathBuf {
        self.certificates.path().join(format!("{name}.crt"))
    }

    fn config(
        &self,
        sslmode: Option<PostgresSslMode>,
        sslrootcert: Option<&str>,
    ) -> DatabaseConfig {
        DatabaseConfig::PostgresVars {
            host: self.host.clone(),
            port: Some(self.port),
            user: "postgres".into(),
            password: Some("postgres".into()),
            database: "postgres".into(),
            sslmode,
            sslrootcert: sslrootcert.map(|ca| self.ca(ca)),
        }
    }

    async fn check(&self, cases: &[(Option<PostgresSslMode>, Option<&str>, Outcome)]) {
        for (sslmode, sslrootcert, expected) in cases {
            let outcome = connect(self.config(*sslmode, *sslrootcert)).await;
            assert_eq!(
                &outcome, expected,
                "sslmode = {sslmode:?}, sslrootcert = {sslrootcert:?}"
            );
        }
    }
}

async fn exec<const N: usize>(container: &ContainerAsync<Postgres>, cmd: [&str; N]) -> Vec<u8> {
    let mut result = container.exec(ExecCommand::new(cmd)).await.unwrap();
    let stdout = result.stdout_to_vec().await.unwrap();
    let stderr = result.stderr_to_vec().await.unwrap();
    assert_eq!(
        result.exit_code().await.unwrap(),
        Some(0),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&stderr)
    );
    stdout
}

async fn connect(config: DatabaseConfig) -> Outcome {
    let url = config.get_formated_postgres_url();
    let mut conn = match PgConnection::connect(url.as_str()).await {
        Ok(conn) => conn,
        // sqlx reports a server without TLS as `Tls`; rustls reports a rejected
        // certificate through the socket, as `InvalidData`.
        Err(sqlx::Error::Tls(_)) => return TlsRefused,
        Err(sqlx::Error::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
            return TlsRefused
        }
        Err(e) => panic!("{url}: {e}"),
    };
    let ssl: bool = sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    if ssl {
        Encrypted
    } else {
        Plaintext
    }
}

#[tokio::test]
async fn sslmode_semantics() {
    use PostgresSslMode::*;

    let server = Server::start().await;

    // TLS off on the server.
    server
        .check(&[
            (None, None, Plaintext),
            (Some(Disable), None, Plaintext),
            (Some(Prefer), None, Plaintext),
            (Some(Require), None, TlsRefused),
            (Some(VerifyFull), Some("ca"), TlsRefused),
        ])
        .await;

    // TLS on, with a certificate that names the host.
    server.serve_tls_with("right").await;
    server
        .check(&[
            (None, None, Encrypted),
            (Some(Disable), None, Plaintext),
            (Some(Prefer), None, Encrypted),
            (Some(Require), None, Encrypted),
            (Some(Require), Some("other-ca"), Encrypted),
            (Some(VerifyCa), Some("ca"), Encrypted),
            (Some(VerifyCa), Some("other-ca"), TlsRefused),
            (Some(VerifyCa), None, TlsRefused),
            (Some(VerifyFull), Some("ca"), Encrypted),
            (Some(VerifyFull), Some("other-ca"), TlsRefused),
            (Some(VerifyFull), Some("bundle"), Encrypted),
        ])
        .await;

    // The URL form carries the same settings as query parameters.
    let mut url = server.config(None, None).get_formated_postgres_url();
    url.query_pairs_mut()
        .append_pair("sslmode", "verify-full")
        .append_pair("sslrootcert", &server.ca("ca").to_string_lossy());
    assert_eq!(
        connect(DatabaseConfig::PostgresUrl { postgres_url: url }).await,
        Encrypted
    );

    // TLS on, with a certificate from the right CA that names another host.
    server.serve_tls_with("wrong").await;
    server
        .check(&[
            (Some(Require), None, Encrypted),
            (Some(VerifyFull), Some("ca"), TlsRefused),
            // libpq accepts this. sqlx 0.8 with rustls 0.23.24 or later also
            // checks the host name for verify-ca (launchbadge/sqlx#3861, fixed in
            // sqlx 0.9): expect `Encrypted` once on sqlx 0.9.
            (Some(VerifyCa), Some("ca"), TlsRefused),
        ])
        .await;
}
