use axum::body::{Body, Bytes};
use futures_util::StreamExt;
use tokio::sync::mpsc::Receiver;

pub fn wav_stream_header(sample_rate: u32) -> Vec<u8> {
    // Streaming WAV: sizes are left as "unknown" so data can be appended live.
    const UNKNOWN: u32 = 0xFFFF_FFFF;
    let mut out = Vec::with_capacity(44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&UNKNOWN.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&UNKNOWN.to_le_bytes());
    out
}

pub fn pcm_body(rx: Receiver<Vec<u8>>) -> Body {
    let chunks = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    let body = chunks.map(|chunk| Ok::<_, std::io::Error>(Bytes::from(chunk)));
    Body::from_stream(body)
}

pub fn wav_body(sample_rate: u32, rx: Receiver<Vec<u8>>) -> Body {
    let header = wav_stream_header(sample_rate);
    let chunks = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    let body = futures_util::stream::once(async move { header })
        .chain(chunks)
        .map(|chunk| Ok::<_, std::io::Error>(Bytes::from(chunk)));
    Body::from_stream(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_wav_header_marks_unknown_sizes() {
        let header = wav_stream_header(24_000);
        assert_eq!(header.len(), 44);
        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(&header[8..16], b"WAVEfmt ");
        assert_eq!(&header[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(header[4..8].try_into().unwrap()),
            0xFFFF_FFFF
        );
        assert_eq!(
            u32::from_le_bytes(header[40..44].try_into().unwrap()),
            0xFFFF_FFFF
        );
        assert_eq!(
            u32::from_le_bytes(header[24..28].try_into().unwrap()),
            24_000
        );
    }
}
