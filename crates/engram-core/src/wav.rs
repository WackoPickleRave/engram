/// Create a streaming-friendly RIFF/WAV header with indeterminate (`0xFFFFFFFF`) sizes.
pub fn make_streaming_wav_header(sample_rate: u32, channels: u16, sample_width: u16) -> [u8; 44] {
    let byte_rate = sample_rate * u32::from(channels) * u32::from(sample_width);
    let block_align = channels * sample_width;
    let bits_per_sample = sample_width * 8;
    let unknown_size: u32 = 0xFFFF_FFFF;

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&unknown_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    hdr[22..24].copy_from_slice(&channels.to_le_bytes());
    hdr[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&bits_per_sample.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&unknown_size.to_le_bytes());
    hdr
}

/// Wrap complete PCM16 mono bytes in a standard finite-length WAV container.
pub fn pcm16_to_wav(pcm16: &[u8], sample_rate: u32) -> Vec<u8> {
    let channels: u16 = 1;
    let sample_width: u16 = 2;
    let byte_rate = sample_rate * u32::from(channels) * u32::from(sample_width);
    let block_align = channels * sample_width;
    let bits_per_sample = sample_width * 8;
    let data_len = pcm16.len() as u32;
    let riff_size = 36u32.saturating_add(data_len);

    let mut out = Vec::with_capacity(44 + pcm16.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm16);
    out
}
