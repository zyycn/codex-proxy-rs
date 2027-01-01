//! Gateway 中继无业务探测，手动检查和原生换证共用对端解析与往返校验

use std::io;

use async_trait::async_trait;
use gateway_admin::{model::system::RelayProbeFailure as Failure, ports::system::RelayProbe};
use rustls::HandshakeKind;
use tokio::net::TcpStream;
use uuid::Uuid;

use super::{HEARTBEAT_TIMEOUT, SocketRelay, TLS_HEALTH_REQUEST, read_frame, write_frame};

pub(super) const MESH_HEALTH_REQUEST: &str = "CPR-RELAY-MESH-HEALTH-v1 ";

struct ProbeError {
    stage: Failure,
    kind: io::ErrorKind,
}

impl ProbeError {
    fn at(stage: Failure) -> impl FnOnce(io::Error) -> Self {
        move |error| Self {
            stage,
            kind: error.kind(),
        }
    }
}

#[async_trait]
impl RelayProbe for SocketRelay {
    fn source_instance_id(&self) -> &str {
        &self.instance
    }

    async fn probe(&self, target: &str) -> Result<(), Failure> {
        let check = async {
            if self.directory.gateway_address(&self.instance).await != Some(self.advertise) {
                return Err(Failure::SourceUnavailable);
            }
            self.probe_peer(target)
                .await
                .map(|_| ())
                .map_err(|error| error.stage)
        };
        self.lifecycle
            .draining()
            .run_until_cancelled(tokio::time::timeout(HEARTBEAT_TIMEOUT, check))
            .await
            .ok_or(Failure::Draining)?
            .map_err(|_| Failure::Timeout)?
    }
}

impl SocketRelay {
    pub(super) async fn probe_after_reload(&self, peer: &str) {
        let result = tokio::time::timeout(HEARTBEAT_TIMEOUT, self.probe_peer(peer))
            .await
            .map_or(Err(io::ErrorKind::TimedOut), |result| {
                result.map_err(|error| error.kind)
            });
        match result {
            Ok(handshake) => tracing::info!(instance = %self.instance, %peer, probe = "success",
                ?handshake, "中继换证后对端探活成功"),
            Err(error_kind) => tracing::warn!(instance = %self.instance, %peer, probe = "failure",
                ?error_kind, "中继换证后对端探活失败"),
        }
    }

    async fn probe_peer(&self, target: &str) -> Result<Option<HandshakeKind>, ProbeError> {
        let address = self
            .directory
            .gateway_address(target)
            .await
            .ok_or(ProbeError {
                stage: Failure::TargetUnavailable,
                kind: io::ErrorKind::NotConnected,
            })?;
        let mut tcp = TcpStream::connect(address)
            .await
            .map_err(ProbeError::at(Failure::Connect))?;
        tcp.set_nodelay(true)
            .map_err(ProbeError::at(Failure::Connect))?;
        if let Some(tls) = &self.tls {
            let mut stream = tls
                .connect_probe(tcp)
                .await
                .map_err(ProbeError::at(Failure::Tls))?;
            verify_reply(&mut stream, TLS_HEALTH_REQUEST, target.as_bytes()).await?;
            return Ok(stream.get_ref().1.handshake_kind());
        }

        let nonce = Uuid::new_v4();
        let request = format!(
            "{MESH_HEALTH_REQUEST}{} {} {target} {nonce}",
            self.cluster, self.instance
        );
        let expected = format!("{nonce} {target}");
        verify_reply(&mut tcp, request.as_bytes(), expected.as_bytes()).await?;
        Ok(None)
    }

    pub(super) async fn answer_mesh_probe(
        &self,
        stream: &mut TcpStream,
        payload: &[u8],
    ) -> io::Result<()> {
        // 部署名至多 63 字节，两个实例 ID 与挑战均为 UUID
        let invalid = io::ErrorKind::InvalidData;
        if payload.len() > 63 + 3 * (1 + 36) {
            return Err(invalid.into());
        }
        let mut fields = std::str::from_utf8(payload)
            .map_err(|_| invalid)?
            .split(' ');
        let cluster = fields.next().ok_or(invalid)?;
        let source = fields.next().ok_or(invalid)?;
        let target = fields.next().ok_or(invalid)?;
        let nonce = Uuid::try_parse(fields.next().ok_or(invalid)?).map_err(|_| invalid)?;
        // 网格核实工作负载身份，目录只确认部署内仍处于登记状态的两个实例
        if fields.next().is_some()
            || cluster != self.cluster
            || target != self.instance
            || source == self.instance
            || Uuid::try_parse(source).is_err()
            || self.directory.gateway_address(source).await.is_none()
            || self.directory.gateway_address(&self.instance).await != Some(self.advertise)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        write_frame(stream, format!("{nonce} {}", self.instance).as_bytes()).await
    }
}

async fn verify_reply(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    request: &[u8],
    expected: &[u8],
) -> Result<(), ProbeError> {
    write_frame(stream, request)
        .await
        .map_err(ProbeError::at(Failure::Exchange))?;
    let reply = read_frame(stream, expected.len())
        .await
        .map_err(ProbeError::at(Failure::Exchange))?;
    if reply.as_ref() != expected {
        return Err(ProbeError {
            stage: Failure::Mismatch,
            kind: io::ErrorKind::InvalidData,
        });
    }
    Ok(())
}
