//! 一次维护窗口内的 Mesh 往返验证。身份由严格网格策略验证，帧不进入委托流程。
use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::net::TcpStream;
use uuid::Uuid;

use super::{HEARTBEAT_TIMEOUT, SocketRelay, read_frame, write_frame};

pub(super) const PREFIX: &[u8] = b"CPR-PAIR-v1 ";
const PATH: &str = "/run/cpr-pair/peer";
const TTL: u64 = 180;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Pair {
    peer: SocketAddr,
    epoch: u64,
}

pub(super) struct Window {
    started: u64,
    selected: std::sync::OnceLock<Pair>,
}

impl Window {
    pub(super) fn new() -> Self {
        Self {
            started: now(),
            selected: std::sync::OnceLock::new(),
        }
    }

    fn select(&self, value: &str, local: SocketAddr, time: u64) -> Option<Pair> {
        let mut fields = value.split_ascii_whitespace();
        if fields.next()? != "v1" {
            return None;
        }
        let own = fields.next()?.parse::<Ipv4Addr>().ok()?;
        let ip = fields.next()?.parse::<Ipv4Addr>().ok()?;
        let epoch = fields.next()?.parse::<u64>().ok()?;
        if fields.next().is_some()
            || local != SocketAddr::from((own, 8444))
            || ip == own
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
            || ip.is_loopback() != own.is_loopback()
            || epoch <= self.started
            || time.checked_sub(epoch)? >= TTL
        {
            return None;
        }
        let pair = Pair {
            peer: SocketAddr::from((ip, 8444)),
            epoch,
        };
        (*self.selected.get_or_init(|| pair) == pair).then_some(pair)
    }
}

impl SocketRelay {
    // 只在启动后的维护期读取本 Pod 只读投射。未投射、重启带旧段均不影响登记与就绪。
    pub(super) async fn check_pair(&self) {
        if !std::path::Path::new(PATH).exists() {
            return;
        }
        let started = tokio::time::Instant::now();
        let mut announced = false;
        while started.elapsed() < Duration::from_secs(600) {
            match tokio::fs::read_to_string(PATH).await {
                Ok(value) if !value.trim().is_empty() => {
                    let Some(pair) = self.pair.select(&value, self.advertise, now()) else {
                        break;
                    };
                    announced = true;
                    if matches!(
                        tokio::time::timeout(HEARTBEAT_TIMEOUT, self.pair_roundtrip(pair)).await,
                        Ok(Ok(()))
                    ) {
                        eprintln!("CPR_PAIR_V1_OK");
                        return;
                    }
                }
                _ if announced => break,
                _ => {}
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        eprintln!("CPR_PAIR_V1_FAILED");
    }

    async fn pair_roundtrip(&self, pair: Pair) -> io::Result<()> {
        let challenge = Uuid::new_v4().simple().to_string();
        let mut frame = PREFIX.to_vec();
        frame.extend_from_slice(format!("{} {challenge} {}", pair.epoch, self.instance).as_bytes());
        let mut stream = TcpStream::connect(pair.peer).await?;
        write_frame(&mut stream, &frame).await?;
        let reply = read_frame(&mut stream, 256).await?;
        self.validate_reply(pair, &challenge, &reply).await
    }

    async fn validate_reply(&self, pair: Pair, challenge: &str, reply: &[u8]) -> io::Result<()> {
        let invalid = io::ErrorKind::InvalidData;
        let (echo, instance) = std::str::from_utf8(reply)
            .map_err(|_| invalid)?
            .split_once(' ')
            .ok_or(invalid)?;
        if echo != challenge
            || instance == self.instance
            || self.directory.gateway_address(instance).await != Some(pair.peer)
            || self.directory.gateway_address(&self.instance).await != Some(self.advertise)
            || now().saturating_sub(pair.epoch) >= TTL
        {
            return Err(invalid.into());
        }
        Ok(())
    }

    pub(super) async fn answer_pair(
        &self,
        stream: &mut TcpStream,
        payload: &[u8],
    ) -> io::Result<()> {
        let invalid = io::ErrorKind::InvalidData;
        let pair = *self.pair.selected.get().ok_or(invalid)?;
        if payload.len() > 256 || now().saturating_sub(pair.epoch) >= TTL {
            return Err(invalid.into());
        }
        let mut fields = std::str::from_utf8(payload)
            .map_err(|_| invalid)?
            .split(' ');
        let epoch = fields.next().ok_or(invalid)?;
        let nonce = fields.next().ok_or(invalid)?;
        let source = fields.next().ok_or(invalid)?;
        if fields.next().is_some()
            || epoch != pair.epoch.to_string()
            || nonce.len() != 32
            || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
            || source == self.instance
            || self.directory.gateway_address(source).await != Some(pair.peer)
            || self.directory.gateway_address(&self.instance).await != Some(self.advertise)
        {
            return Err(invalid.into());
        }
        write_frame(stream, format!("{nonce} {}", self.instance).as_bytes()).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_window_pins_one_fresh_peer() {
        let window = Window {
            started: 100,
            selected: std::sync::OnceLock::new(),
        };
        let local = "192.0.2.1:8444".parse().unwrap();
        let select = |value, time| window.select(value, local, time).is_some();
        for invalid in [
            "v1 192.0.2.1 192.0.2.2 100",
            "v1 192.0.2.1 192.0.2.2 102",
            "v1 192.0.2.2 192.0.2.1 101",
            "v1 192.0.2.1 192.0.2.1 101",
            "v1 192.0.2.1 127.0.0.1 101",
            "v1 192.0.2.1 192.0.2.2 101 extra",
        ] {
            assert!(!select(invalid, 101));
        }
        let valid = "v1 192.0.2.1 192.0.2.2 101";
        assert!(select(valid, 101));
        assert!(select(valid, 280));
        assert!(!select(valid, 281));
        assert!(!select("v1 192.0.2.1 192.0.2.3 101", 102));
        assert!(!select("v1 192.0.2.1 192.0.2.2 102", 102));
    }
}
