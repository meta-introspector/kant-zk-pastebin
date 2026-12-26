//! `/kant/put/1` — hand a block to a peer over its own stream, and read one
//! byte back.
//!
//! This exists because `request_response` cannot carry a large request through
//! a circuit relay. Its outbound handler writes the request, half-closes the
//! stream, and only then reads the response
//! (`libp2p-request-response/src/handler.rs`); the relay's copy loop treats that
//! EOF as "the source is finished" and closes the destination
//! (`libp2p-relay/src/copy_future.rs`). A request above a couple of KiB loses
//! that race, so the block is stored on the far side and the ack is thrown
//! away — which is exactly what a 256 KiB paste block did.
//!
//! Here the frame is written, the writer keeps the stream open, and the answer
//! is a single byte after the data. Deleting the close-before-reply is the
//! whole fix; nothing is tuned around it.
//!
//! Wire format, so another implementation can be written from this comment:
//!
//! ```text
//! "KPUT" 0x01          magic and version, 5 bytes
//! u32 be               length of the cid string
//! cid                  ascii, as it appears in a URL
//! u64 be               length of the block
//! block                the raw block bytes
//! u8                   answer: 0 stored, 1 refused, 2 error
//! ```

use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use libp2p::StreamProtocol;

use crate::store::{self, BlockStore};

pub const PROTOCOL_NAME: &str = "/kant/put/1";

/// A paste block is 256 KiB by contract; the ceiling is the request-response
/// limit this protocol replaces, so nothing that used to travel now cannot.
pub const MAX_BLOCK: usize = 1 << 20;

const MAGIC: [u8; 5] = *b"KPUT\x01";
const MAX_CID: usize = 512;

/// The peer verified the hash and wrote the block.
pub const ACK_STORED: u8 = 0;
/// The CID would not parse, or the bytes do not hash to it. Nothing written.
pub const ACK_REFUSED: u8 = 1;
/// The peer read the block but could not write it (disk error).
pub const ACK_ERROR: u8 = 2;

pub fn protocol() -> StreamProtocol {
    StreamProtocol::new(PROTOCOL_NAME)
}

fn invalid(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_string())
}

pub async fn write_block<W: AsyncWrite + Unpin>(
    w: &mut W,
    cid: &str,
    data: &[u8],
) -> std::io::Result<()> {
    if cid.is_empty() || cid.len() > MAX_CID {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("cid is {} bytes, limit {MAX_CID}", cid.len()),
        ));
    }
    if data.len() > MAX_BLOCK {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("block is {} bytes, limit {MAX_BLOCK}", data.len()),
        ));
    }
    let mut header = Vec::with_capacity(MAGIC.len() + 4 + cid.len() + 8);
    header.extend_from_slice(&MAGIC);
    header.extend_from_slice(&(cid.len() as u32).to_be_bytes());
    header.extend_from_slice(cid.as_bytes());
    header.extend_from_slice(&(data.len() as u64).to_be_bytes());
    w.write_all(&header).await?;
    w.write_all(data).await?;
    w.flush().await
}

pub async fn read_block<R: AsyncRead + Unpin>(
    r: &mut R,
) -> std::io::Result<(String, Vec<u8>)> {
    let mut magic = [0u8; MAGIC.len()];
    r.read_exact(&mut magic).await?;
    if magic != MAGIC {
        return Err(invalid("not a /kant/put/1 frame"));
    }
    let cid_len = read_u32(r).await? as usize;
    if cid_len == 0 || cid_len > MAX_CID {
        return Err(invalid("cid length out of range"));
    }
    let mut cid = vec![0u8; cid_len];
    r.read_exact(&mut cid).await?;
    let cid = String::from_utf8(cid).map_err(|_| invalid("cid is not ascii"))?;

    let len = read_u64(r).await?;
    if len > MAX_BLOCK as u64 {
        return Err(invalid("block length out of range"));
    }
    // The header is verified before the body is read, so a hostile length is
    // refused before it can become an allocation.
    let mut data = vec![0u8; len as usize];
    r.read_exact(&mut data).await?;
    Ok((cid, data))
}

async fn read_u32<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).await?;
    Ok(u32::from_be_bytes(b))
}

async fn read_u64<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).await?;
    Ok(u64::from_be_bytes(b))
}

pub async fn write_ack<W: AsyncWrite + Unpin>(w: &mut W, ack: u8) -> std::io::Result<()> {
    w.write_all(&[ack]).await?;
    w.flush().await
}

pub async fn read_ack<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b).await?;
    Ok(b[0])
}

/// Serve one inbound stream: read the block, let the store decide whether it is
/// the block it claims to be, answer with one byte. Returns whether the block
/// was written.
pub async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    store: &dyn BlockStore,
) -> Result<bool, String> {
    let (cid_text, data) = match read_block(&mut stream).await {
        Ok(frame) => frame,
        Err(e) => {
            let _ = write_ack(&mut stream, ACK_ERROR).await;
            return Err(format!("put frame: {e}"));
        }
    };
    let ack = match store::parse_cid(&cid_text) {
        Err(e) => {
            log::warn!("/kant/put/1: bad cid {cid_text}: {e}");
            ACK_REFUSED
        }
        Ok(cid) => match store.put(&cid, &data) {
            Ok(()) => ACK_STORED,
            Err(e) => {
                log::warn!("/kant/put/1: refusing {cid_text}: {e}");
                ACK_REFUSED
            }
        },
    };
    if let Err(e) = write_ack(&mut stream, ack).await {
        return Err(format!("answer: {e}"));
    }
    let _ = stream.close().await;
    Ok(ack == ACK_STORED)
}

/// Push one block and wait for the answer. `Ok` means the peer wrote it.
pub async fn push<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    cid: &str,
    data: &[u8],
) -> Result<(), String> {
    write_block(&mut stream, cid, data)
        .await
        .map_err(|e| format!("send {cid}: {e}"))?;
    let ack = read_ack(&mut stream)
        .await
        .map_err(|e| format!("no answer for {cid}: {e}"))?;
    match ack {
        ACK_STORED => Ok(()),
        ACK_REFUSED => Err(format!(
            "peer refused {cid}: the bytes do not hash to it, or the cid is unknown"
        )),
        ACK_ERROR => Err(format!("peer could not frame {cid}")),
        other => Err(format!("peer answered {other}, which this version does not know")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;
    use cid::Cid;

    fn cid_of(data: &[u8]) -> Cid {
        use sha2::Digest;
        let mh = cid::multihash::Multihash::wrap(0x12, &sha2::Sha256::digest(data)).unwrap();
        Cid::new_v1(0x55, mh)
    }

    fn block(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i.wrapping_mul(17).wrapping_add(3)) as u8).collect()
    }

    #[test]
    fn a_frame_round_trips_at_the_size_that_used_to_fail() {
        futures::executor::block_on(async {
            let data = block(262_144);
            let cid = cid_of(&data).to_string();
            let mut wire = Vec::new();
            write_block(&mut wire, &cid, &data).await.unwrap();
            assert_eq!(wire.len(), 5 + 4 + cid.len() + 8 + data.len());

            let mut cursor = &wire[..];
            let (read_cid, read_data) = read_block(&mut cursor).await.unwrap();
            assert_eq!(read_cid, cid);
            assert_eq!(read_data, data);
        });
    }

    #[test]
    fn a_frame_that_lies_about_its_length_is_refused_before_allocating() {
        futures::executor::block_on(async {
            let mut wire = Vec::new();
            wire.extend_from_slice(&MAGIC);
            wire.extend_from_slice(&3u32.to_be_bytes());
            wire.extend_from_slice(b"abc");
            wire.extend_from_slice(&(MAX_BLOCK as u64 + 1).to_be_bytes());
            let mut cursor = &wire[..];
            let err = read_block(&mut cursor).await.unwrap_err();
            assert!(err.to_string().contains("out of range"), "{err}");
        });
    }

    #[test]
    fn garbage_is_not_mistaken_for_a_frame() {
        futures::executor::block_on(async {
            let mut cursor = &b"GET / HTTP/1.1\r\n"[..];
            assert!(read_block(&mut cursor).await.is_err());
        });
    }

    #[test]
    fn serve_writes_the_block_and_answers_stored() {
        futures::executor::block_on(async {
            let store = MemoryStore::new();
            let data = block(262_144);
            let cid = cid_of(&data).to_string();
            let mut io = ScriptedIo::reading(frame(&cid, &data).await);

            assert!(serve(&mut io, &store).await.unwrap());
            assert_eq!(io.written, vec![ACK_STORED]);
            assert_eq!(store.get(&cid_of(&data)).unwrap(), data);
        });
    }

    #[test]
    fn serve_refuses_bytes_that_do_not_hash_to_the_cid() {
        futures::executor::block_on(async {
            let store = MemoryStore::new();
            let data = block(1024);
            let cid = cid_of(&data).to_string();
            store.put(&cid_of(&data), &data).unwrap();

            // Same name, different bytes: the store's hash check is the only
            // thing standing between a peer and a poisoned block. (Not
            // `block(1024)` again — that is the same bytes, and would store.)
            let mut lie = block(1024);
            lie[500] ^= 0xff;
            let mut io = ScriptedIo::reading(frame(&cid, &lie).await);

            assert!(!serve(&mut io, &store).await.unwrap());
            assert_eq!(io.written, vec![ACK_REFUSED]);
            assert_eq!(store.get(&cid_of(&data)).unwrap(), data);
        });
    }

    #[test]
    fn a_bad_cid_is_refused_rather_than_written() {
        futures::executor::block_on(async {
            let store = MemoryStore::new();
            let mut io = ScriptedIo::reading(frame("not-a-cid", b"bytes").await);
            assert!(!serve(&mut io, &store).await.unwrap());
            assert_eq!(io.written, vec![ACK_REFUSED]);
            assert_eq!(store.len(), 0);
        });
    }

    #[test]
    fn push_reports_what_the_peer_said() {
        futures::executor::block_on(async {
            let data = block(4096);
            let cid = cid_of(&data).to_string();

            // The peer's side of a push is one byte; the frame only travels
            // one way, which is the entire point of the protocol.
            let mut ok = ScriptedIo::reading(vec![ACK_STORED]);
            push(&mut ok, &cid, &data).await.unwrap();

            let mut refused = ScriptedIo::reading(vec![ACK_REFUSED]);
            let err = push(&mut refused, &cid, &data).await.unwrap_err();
            assert!(err.contains("refused"), "{err}");

            let mut silent = ScriptedIo::reading(Vec::new());
            let err = push(&mut silent, &cid, &data).await.unwrap_err();
            assert!(err.contains("no answer"), "{err}");
        });
    }

    async fn frame(cid: &str, data: &[u8]) -> Vec<u8> {
        let mut wire = Vec::new();
        write_block(&mut wire, cid, data).await.unwrap();
        wire
    }

    /// Reads the bytes it was given, then records what the code under test
    /// writes. `futures::io` has no duplex helper, and a tokio one would make
    /// this module tokio-only — it also runs in a page.
    struct ScriptedIo {
        read: Vec<u8>,
        at: usize,
        written: Vec<u8>,
    }

    impl ScriptedIo {
        fn reading(read: Vec<u8>) -> Self {
            ScriptedIo { read, at: 0, written: Vec::new() }
        }
    }

    impl AsyncRead for ScriptedIo {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let n = (self.read.len() - self.at).min(buf.len());
            buf[..n].copy_from_slice(&self.read[self.at..self.at + n]);
            self.at += n;
            std::task::Poll::Ready(Ok(n))
        }
    }

    impl AsyncWrite for ScriptedIo {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.written.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
}
