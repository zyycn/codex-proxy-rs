//! 原生中继的双向 TLS 身份、证书轮换与新连接校验

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use arc_swap::ArcSwap;
use rustls::{
    CertificateError, ClientConfig, RootCertStore, ServerConfig,
    client::{Resumption, WebPkiServerVerifier, danger::ServerCertVerifier},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    server::{WebPkiClientVerifier, danger::ClientCertVerifier},
};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector, client, server};

const GATEWAY_NAME: &str = "cpr-gateway.internal";

pub(super) struct NativeTls {
    directory: PathBuf,
    active: ArcSwap<Snapshot>,
    last_peer: Mutex<Option<String>>,
}

struct Snapshot {
    digest: [u8; 32],
    leaf_sha256: String,
    acceptor: TlsAcceptor,
    connector: TlsConnector,
    chain: Vec<CertificateDer<'static>>,
    server_verifier: Arc<WebPkiServerVerifier>,
    client_verifier: Arc<dyn ClientCertVerifier>,
    valid_from: i64,
    valid_through: i64,
}

impl NativeTls {
    pub(super) async fn load(directory: PathBuf, instance: &str) -> io::Result<Self> {
        let snapshot = load_snapshot(directory.clone(), None)
            .await?
            .ok_or_else(|| io::Error::other("missing initial TLS snapshot"))?;
        snapshot.log_activation(instance);
        Ok(Self {
            directory,
            active: ArcSwap::from_pointee(snapshot),
            last_peer: Mutex::new(None),
        })
    }

    pub(super) async fn reload(&self, instance: &str) -> io::Result<bool> {
        let digest = self.active.load().digest;
        let Some(snapshot) = load_snapshot(self.directory.clone(), Some(digest)).await? else {
            return Ok(false);
        };
        let snapshot = Arc::new(snapshot);
        self.active.store(snapshot.clone());
        snapshot.log_activation(instance);
        Ok(true)
    }

    pub(super) fn remember_peer(&self, instance: &str) {
        // 并发委托只需记住其中一个对端，不能为探活排队
        if let Ok(mut peer) = self.last_peer.try_lock()
            && peer.as_deref() != Some(instance)
        {
            *peer = Some(instance.to_owned());
        }
    }

    pub(super) fn last_peer(&self) -> Option<String> {
        self.last_peer.lock().ok()?.clone()
    }

    fn current(&self) -> io::Result<Arc<Snapshot>> {
        let active = self.active.load_full();
        let now = chrono::Utc::now().timestamp();
        // 有效期交集之外可能仍有可用的交叉签名路径，由 rustls 重新裁决
        if !(active.valid_from..=active.valid_through).contains(&now) {
            active.verify()?;
        }
        Ok(active)
    }

    pub(super) fn is_valid(&self) -> bool {
        self.current().is_ok()
    }

    pub(super) async fn accept(
        &self,
        socket: TcpStream,
    ) -> io::Result<server::TlsStream<TcpStream>> {
        let snapshot = self.current()?;
        let stream = snapshot.acceptor.accept(socket).await?;
        snapshot.log_handshake(stream.get_ref().1);
        Ok(stream)
    }

    pub(super) async fn connect(
        &self,
        socket: TcpStream,
    ) -> io::Result<client::TlsStream<TcpStream>> {
        let snapshot = self.current()?;
        let stream = snapshot.connector.connect(server_name()?, socket).await?;
        snapshot.log_handshake(stream.get_ref().1);
        Ok(stream)
    }

    pub(super) async fn connect_probe(
        &self,
        socket: TcpStream,
    ) -> io::Result<client::TlsStream<TcpStream>> {
        let snapshot = self.current()?;
        // 恢复会话会沿用上次认证的证书，探活必须重新验证双方证书链
        let mut config = snapshot.connector.config().as_ref().clone();
        config.resumption = Resumption::disabled();
        let stream = TlsConnector::from(Arc::new(config))
            .connect(server_name()?, socket)
            .await?;
        snapshot.log_handshake(stream.get_ref().1);
        Ok(stream)
    }
}

fn server_name() -> io::Result<ServerName<'static>> {
    GATEWAY_NAME.try_into().map_err(io::Error::other)
}

async fn load_snapshot(
    directory: PathBuf,
    active: Option<[u8; 32]>,
) -> io::Result<Option<Snapshot>> {
    tokio::task::spawn_blocking(move || {
        let files = read_files(&directory)?;
        let mut hash = Sha256::new();
        for file in &files {
            hash.update((file.len() as u64).to_be_bytes());
            hash.update(file);
        }
        let digest = hash.finalize().into();
        if Some(digest) == active {
            return Ok(None);
        }
        // 逐个打开文件可能跨过目录切换，不能把两代材料混在同一份配置里
        if files != read_files(&directory)? {
            return Err(io::Error::other("inconsistent_snapshot"));
        }
        Snapshot::build(files, digest).map(Some)
    })
    .await
    .map_err(|_| io::Error::other("reload_task"))?
}

fn read_files(directory: &Path) -> io::Result<[Vec<u8>; 3]> {
    Ok([
        fs::read(directory.join("ca.crt")).map_err(|_| io::Error::other("read_ca"))?,
        fs::read(directory.join("tls.crt")).map_err(|_| io::Error::other("read_chain"))?,
        fs::read(directory.join("tls.key")).map_err(|_| io::Error::other("read_key"))?,
    ])
}

impl Snapshot {
    fn build([ca, certificates, private_key]: [Vec<u8>; 3], digest: [u8; 32]) -> io::Result<Self> {
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&ca) {
            roots
                .add(cert.map_err(|_| io::Error::other("parse_ca"))?)
                .map_err(|_| io::Error::other("invalid_ca"))?;
        }
        let roots = Arc::new(roots);
        let chain = CertificateDer::pem_slice_iter(&certificates)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| io::Error::other("parse_chain"))?;
        let leaf_sha256 = fingerprint(
            chain
                .first()
                .ok_or_else(|| io::Error::other("empty_chain"))?,
        );
        let key = PrivateKeyDer::from_pem_slice(&private_key)
            .map_err(|_| io::Error::other("parse_key"))?;
        let mut valid_from = i64::MIN;
        let mut valid_through = i64::MAX;
        for cert in &chain {
            let (_, parsed) = x509_parser::parse_x509_certificate(cert.as_ref())
                .map_err(|_| io::Error::other("invalid_certificate"))?;
            valid_from = valid_from.max(parsed.validity().not_before.timestamp());
            valid_through = valid_through.min(parsed.validity().not_after.timestamp());
        }
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server_verifier =
            WebPkiServerVerifier::builder_with_provider(roots.clone(), provider.clone())
                .build()
                .map_err(|_| io::Error::other("server_verifier"))?;
        let client_verifier = WebPkiClientVerifier::builder_with_provider(roots, provider.clone())
            .build()
            .map_err(|_| io::Error::other("client_verifier"))?;
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| io::Error::other("server_versions"))?
            .with_client_cert_verifier(client_verifier.clone())
            .with_single_cert(chain.clone(), key.clone_key())
            .map_err(|_| io::Error::other("server_certificate_or_key"))?;
        let client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| io::Error::other("client_versions"))?
            .with_webpki_verifier(server_verifier.clone())
            .with_client_auth_cert(chain.clone(), key)
            .map_err(|_| io::Error::other("client_certificate_or_key"))?;
        let snapshot = Self {
            digest,
            leaf_sha256,
            acceptor: TlsAcceptor::from(Arc::new(server)),
            connector: TlsConnector::from(Arc::new(client)),
            chain,
            server_verifier,
            client_verifier,
            valid_from,
            valid_through,
        };
        snapshot.verify()?;
        Ok(snapshot)
    }

    fn verify(&self) -> io::Result<()> {
        let (leaf, intermediates) = self
            .chain
            .split_first()
            .ok_or_else(|| io::Error::other("empty_chain"))?;
        let now = UnixTime::now();
        self.server_verifier
            .verify_server_cert(leaf, intermediates, &server_name()?, &[], now)
            .map_err(|error| {
                io::Error::other(match error {
                    rustls::Error::InvalidCertificate(
                        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. },
                    ) => "not_valid_yet",
                    rustls::Error::InvalidCertificate(
                        CertificateError::Expired | CertificateError::ExpiredContext { .. },
                    ) => "expired",
                    _ => "invalid_server_certificate",
                })
            })?;
        self.client_verifier
            .verify_client_cert(leaf, intermediates, now)
            .map_err(|_| io::Error::other("invalid_client_certificate"))?;
        Ok(())
    }

    fn log_activation(&self, instance: &str) {
        tracing::info!(%instance, certificate_sha256 = %self.leaf_sha256,
            valid_from = self.valid_from, valid_through = self.valid_through, "中继双向 TLS 证书已加载");
    }

    fn log_handshake(&self, state: &rustls::CommonState) {
        if tracing::enabled!(tracing::Level::DEBUG)
            && let Some(peer) = state.peer_certificates().and_then(|certs| certs.first())
            && let Ok((_, parsed)) = x509_parser::parse_x509_certificate(peer.as_ref())
        {
            tracing::debug!(certificate_sha256 = %self.leaf_sha256,
                peer_certificate_sha256 = %fingerprint(peer),
                peer_certificate_not_before = parsed.validity().not_before.timestamp(),
                peer_certificate_not_after = parsed.validity().not_after.timestamp(),
                handshake = ?state.handshake_kind(), "中继双向 TLS 握手成功");
        }
    }
}

fn fingerprint(cert: &CertificateDer<'_>) -> String {
    hex::encode(Sha256::digest(cert.as_ref()))
}
