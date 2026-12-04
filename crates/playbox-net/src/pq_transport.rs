//! Post-asymmetric transport fallback for Playbox rooms.
//!
//! Isolates classical QUIC/TLS (`iroh`) behind a pluggable [`FrameTransport`] trait and provides
//! [`PqEpochChannel`]: a pure hash-based authenticated channel (mutually authenticated `SLH-DSA`
//! handshake + BLAKE3-keyed stream cipher & MAC + strict monotonic sequence anti-replay +
//! per-epoch frame cap + forward-secret epoch ratcheting).

use std::io::{Read, Write};
use std::net::TcpStream;

use playbox_core::pq::{
    sign_slhdsa256, verify_slhdsa256, AssumptionFloor, PqError, SLHDSA256_PK_LEN, SLHDSA256_SIG_LEN,
};
use thiserror::Error;

pub const DEFAULT_MAX_FRAMES_PER_EPOCH: u64 = 10_000;
pub const MAX_PQ_FRAME_BYTES: usize = 4 * 1024 * 1024;
const HANDSHAKE_CTX: &[u8] = b"playbox.pq_transport.handshake.v1";

#[derive(Debug, Error)]
pub enum PqTransportError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("pq signature error: {0}")]
    Pq(#[from] PqError),
    #[error("peer SLH-DSA-SHA2-256f handshake verification failed")]
    HandshakeAuthFailed,
    #[error("frame exceeds maximum size ({0} > {MAX_PQ_FRAME_BYTES})")]
    FrameTooLarge(usize),
    #[error("sequence mismatch: expected {expected}, got {got}")]
    SequenceMismatch { expected: u64, got: u64 },
    #[error("epoch mismatch: expected {expected}, got {got}")]
    EpochMismatch { expected: u64, got: u64 },
    #[error("authentication tag mismatch")]
    TagMismatch,
    #[error("epoch frame limit exceeded ({limit}); call ratchet_epoch with fresh entropy")]
    EpochLimitExceeded { limit: u64 },
}

/// Pluggable framed transport abstraction allowing Playbox rooms to swap `iroh` QUIC/TLS for
/// post-asymmetric authenticated channels when classical transport assumptions weaken.
pub trait FrameTransport {
    /// Minimum cryptographic assumption floor enforced by this transport.
    fn security_floor(&self) -> AssumptionFloor;
    /// Send one authenticated frame.
    ///
    /// # Errors
    ///
    /// Returns an error on IO failure, oversized frame, or exhausted epoch frame cap.
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), PqTransportError>;
    /// Receive and authenticate one frame.
    ///
    /// # Errors
    ///
    /// Returns an error on IO failure, replay, epoch mismatch, or MAC failure.
    fn recv_frame(&mut self) -> Result<Vec<u8>, PqTransportError>;
}

/// Mutually authenticated post-asymmetric TCP channel with BLAKE3-AEAD framing and forward-secret
/// epoch ratcheting (aligned with `tessera-net::AuthenticatedChannel`).
pub struct PqEpochChannel {
    stream: TcpStream,
    tx_key: [u8; 32],
    rx_key: [u8; 32],
    tx_seq: u64,
    rx_seq: u64,
    epoch: u64,
    max_frames_per_epoch: u64,
}

impl PqEpochChannel {
    /// Initiate a mutually authenticated `SLH-DSA-SHA2-256f` session over TCP using a 32-byte
    /// pre-shared/QKD/OTP secret `psk` and pinned peer `SLH-DSA-SHA2-256f` public key.
    ///
    /// # Errors
    ///
    /// Fails closed if IO fails or the peer's `SLH-DSA-SHA2-256f` handshake signature does not match.
    pub fn connect(
        mut stream: TcpStream,
        psk: &[u8; 32],
        my_sk: &[u8],
        my_pk: &[u8],
        peer_pk: &[u8],
        client_nonce: [u8; 32],
    ) -> Result<Self, PqTransportError> {
        if my_pk.len() != SLHDSA256_PK_LEN || peer_pk.len() != SLHDSA256_PK_LEN {
            return Err(PqTransportError::HandshakeAuthFailed);
        }
        let client_sig = sign_slhdsa256(my_sk, &client_nonce, HANDSHAKE_CTX)?;
        stream.write_all(&client_nonce)?;
        stream.write_all(&client_sig)?;
        stream.flush()?;

        let mut server_nonce = [0u8; 32];
        let mut server_sig = vec![0u8; SLHDSA256_SIG_LEN];
        stream.read_exact(&mut server_nonce)?;
        stream.read_exact(&mut server_sig)?;

        let mut transcript = [0u8; 64];
        transcript[..32].copy_from_slice(&client_nonce);
        transcript[32..].copy_from_slice(&server_nonce);
        if !verify_slhdsa256(peer_pk, &transcript, &server_sig, HANDSHAKE_CTX) {
            return Err(PqTransportError::HandshakeAuthFailed);
        }

        let (tx_key, rx_key) = derive_session_keys(psk, &client_nonce, &server_nonce, true);
        Ok(Self {
            stream,
            tx_key,
            rx_key,
            tx_seq: 0,
            rx_seq: 0,
            epoch: 0,
            max_frames_per_epoch: DEFAULT_MAX_FRAMES_PER_EPOCH,
        })
    }

    /// Accept a mutually authenticated `SLH-DSA-SHA2-256f` session over TCP.
    ///
    /// # Errors
    ///
    /// Fails closed if IO fails or the client's `SLH-DSA-SHA2-256f` handshake signature does not match.
    pub fn accept(
        mut stream: TcpStream,
        psk: &[u8; 32],
        my_sk: &[u8],
        my_pk: &[u8],
        peer_pk: &[u8],
        server_nonce: [u8; 32],
    ) -> Result<Self, PqTransportError> {
        if my_pk.len() != SLHDSA256_PK_LEN || peer_pk.len() != SLHDSA256_PK_LEN {
            return Err(PqTransportError::HandshakeAuthFailed);
        }
        let mut client_nonce = [0u8; 32];
        let mut client_sig = vec![0u8; SLHDSA256_SIG_LEN];
        stream.read_exact(&mut client_nonce)?;
        stream.read_exact(&mut client_sig)?;
        if !verify_slhdsa256(peer_pk, &client_nonce, &client_sig, HANDSHAKE_CTX) {
            return Err(PqTransportError::HandshakeAuthFailed);
        }

        let mut transcript = [0u8; 64];
        transcript[..32].copy_from_slice(&client_nonce);
        transcript[32..].copy_from_slice(&server_nonce);
        let server_sig = sign_slhdsa256(my_sk, &transcript, HANDSHAKE_CTX)?;
        stream.write_all(&server_nonce)?;
        stream.write_all(&server_sig)?;
        stream.flush()?;

        let (tx_key, rx_key) = derive_session_keys(psk, &client_nonce, &server_nonce, false);
        Ok(Self {
            stream,
            tx_key,
            rx_key,
            tx_seq: 0,
            rx_seq: 0,
            epoch: 0,
            max_frames_per_epoch: DEFAULT_MAX_FRAMES_PER_EPOCH,
        })
    }

    #[must_use]
    pub const fn with_max_frames_per_epoch(mut self, limit: u64) -> Self {
        self.max_frames_per_epoch = limit;
        self
    }

    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Forward-secretly ratchet session keys into the next epoch using fresh QKD/OTP entropy.
    pub fn ratchet_epoch(&mut self, fresh_entropy: &[u8; 32]) {
        self.epoch = self.epoch.saturating_add(1);
        self.tx_key = ratchet_key(&self.tx_key, fresh_entropy, self.epoch);
        self.rx_key = ratchet_key(&self.rx_key, fresh_entropy, self.epoch);
        self.tx_seq = 0;
        self.rx_seq = 0;
    }
}

impl FrameTransport for PqEpochChannel {
    fn security_floor(&self) -> AssumptionFloor {
        AssumptionFloor::HashPqai256
    }

    fn send_frame(&mut self, payload: &[u8]) -> Result<(), PqTransportError> {
        if payload.len() > MAX_PQ_FRAME_BYTES {
            return Err(PqTransportError::FrameTooLarge(payload.len()));
        }
        if self.tx_seq >= self.max_frames_per_epoch {
            return Err(PqTransportError::EpochLimitExceeded {
                limit: self.max_frames_per_epoch,
            });
        }
        let seq = self.tx_seq;
        let epoch = self.epoch;
        let ct = xor_keystream(&self.tx_key, epoch, seq, payload);
        let tag = compute_tag(&self.tx_key, epoch, seq, &ct);

        let len = u32::try_from(ct.len()).map_err(|_| PqTransportError::FrameTooLarge(ct.len()))?;
        self.stream.write_all(&epoch.to_be_bytes())?;
        self.stream.write_all(&seq.to_be_bytes())?;
        self.stream.write_all(&len.to_be_bytes())?;
        self.stream.write_all(&ct)?;
        self.stream.write_all(&tag)?;
        self.stream.flush()?;
        self.tx_seq += 1;
        Ok(())
    }

    fn recv_frame(&mut self) -> Result<Vec<u8>, PqTransportError> {
        if self.rx_seq >= self.max_frames_per_epoch {
            return Err(PqTransportError::EpochLimitExceeded {
                limit: self.max_frames_per_epoch,
            });
        }
        let mut hdr = [0u8; 20];
        self.stream.read_exact(&mut hdr)?;
        let epoch = u64::from_be_bytes(hdr[0..8].try_into().expect("8 bytes"));
        let seq = u64::from_be_bytes(hdr[8..16].try_into().expect("8 bytes"));
        let len = u32::from_be_bytes(hdr[16..20].try_into().expect("4 bytes")) as usize;

        if epoch != self.epoch {
            return Err(PqTransportError::EpochMismatch {
                expected: self.epoch,
                got: epoch,
            });
        }
        if seq != self.rx_seq {
            return Err(PqTransportError::SequenceMismatch {
                expected: self.rx_seq,
                got: seq,
            });
        }
        if len > MAX_PQ_FRAME_BYTES {
            return Err(PqTransportError::FrameTooLarge(len));
        }

        let mut ct = vec![0u8; len];
        let mut tag = [0u8; 32];
        self.stream.read_exact(&mut ct)?;
        self.stream.read_exact(&mut tag)?;

        let expected_tag = compute_tag(&self.rx_key, epoch, seq, &ct);
        if !ct_eq_32(&tag, &expected_tag) {
            return Err(PqTransportError::TagMismatch);
        }
        self.rx_seq += 1;
        Ok(xor_keystream(&self.rx_key, epoch, seq, &ct))
    }
}

fn derive_session_keys(
    psk: &[u8; 32],
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
    is_client: bool,
) -> ([u8; 32], [u8; 32]) {
    let mut material = [0u8; 96];
    material[..32].copy_from_slice(psk);
    material[32..64].copy_from_slice(client_nonce);
    material[64..].copy_from_slice(server_nonce);
    let c2s = blake3::derive_key("playbox.pq_transport.c2s.v1", &material);
    let s2c = blake3::derive_key("playbox.pq_transport.s2c.v1", &material);
    if is_client {
        (c2s, s2c)
    } else {
        (s2c, c2s)
    }
}

fn ratchet_key(cur: &[u8; 32], entropy: &[u8; 32], epoch: u64) -> [u8; 32] {
    let mut input = [0u8; 72];
    input[..32].copy_from_slice(cur);
    input[32..64].copy_from_slice(entropy);
    input[64..].copy_from_slice(&epoch.to_be_bytes());
    blake3::derive_key("playbox.pq_transport.ratchet.v1", &input)
}

fn xor_keystream(key: &[u8; 32], epoch: u64, seq: u64, data: &[u8]) -> Vec<u8> {
    let mut h = blake3::Hasher::new_keyed(key);
    h.update(b"stream");
    h.update(&epoch.to_be_bytes());
    h.update(&seq.to_be_bytes());
    let mut xof = h.finalize_xof();
    let mut out = vec![0u8; data.len()];
    xof.fill(&mut out);
    for (o, b) in out.iter_mut().zip(data.iter()) {
        *o ^= *b;
    }
    out
}

fn compute_tag(key: &[u8; 32], epoch: u64, seq: u64, ct: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_keyed(key);
    h.update(b"tag");
    h.update(&epoch.to_be_bytes());
    h.update(&seq.to_be_bytes());
    h.update(&(ct.len() as u64).to_be_bytes());
    h.update(ct);
    *h.finalize().as_bytes()
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use playbox_core::pq::derive_slhdsa256_from_ed25519_seed;
    use std::net::TcpListener;

    #[test]
    fn pq_epoch_channel_roundtrip_cap_and_ratchet() {
        let (c_pk, c_sk) = derive_slhdsa256_from_ed25519_seed(&[1u8; 32]);
        let (s_pk, s_sk) = derive_slhdsa256_from_ed25519_seed(&[2u8; 32]);
        let psk = [0xA5u8; 32];

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");

        let s_pk_c = s_pk.clone();
        let c_pk_s = c_pk.clone();
        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().expect("accept");
            let mut ch = PqEpochChannel::accept(sock, &psk, &s_sk, &s_pk, &c_pk_s, [0x22u8; 32])
                .expect("server accept")
                .with_max_frames_per_epoch(2);
            assert_eq!(ch.security_floor(), AssumptionFloor::HashPqai256);
            assert_eq!(ch.recv_frame().unwrap(), b"msg-0");
            assert_eq!(ch.recv_frame().unwrap(), b"msg-1");
            assert!(matches!(
                ch.recv_frame(),
                Err(PqTransportError::EpochLimitExceeded { limit: 2 })
            ));
            ch.ratchet_epoch(&[0x99u8; 32]);
            assert_eq!(ch.epoch(), 1);
            assert_eq!(ch.recv_frame().unwrap(), b"epoch-1-msg");
            ch.send_frame(b"server-ack").unwrap();
        });

        let sock = TcpStream::connect(addr).expect("connect");
        let mut client = PqEpochChannel::connect(sock, &psk, &c_sk, &c_pk, &s_pk_c, [0x11u8; 32])
            .expect("client connect")
            .with_max_frames_per_epoch(2);
        client.send_frame(b"msg-0").unwrap();
        client.send_frame(b"msg-1").unwrap();
        assert!(matches!(
            client.send_frame(b"overflow"),
            Err(PqTransportError::EpochLimitExceeded { limit: 2 })
        ));
        client.ratchet_epoch(&[0x99u8; 32]);
        client.send_frame(b"epoch-1-msg").unwrap();
        assert_eq!(client.recv_frame().unwrap(), b"server-ack");
        server.join().expect("server thread");
    }
}
