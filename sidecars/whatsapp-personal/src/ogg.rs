//! Ogg Opus voice notes: the played length and a waveform preview, read from the file itself so a
//! voice note shows its length and shape in WhatsApp whichever client sent it.

/// What a voice note needs besides its bytes.
pub struct VoiceInfo {
    /// Played length in whole seconds (at least 1).
    pub seconds: u32,
    /// 64 values from 0 to 100, the preview WhatsApp draws.
    pub waveform: Vec<u8>,
}

const WAVEFORM_BARS: usize = 64;

/// Read an Ogg Opus file; None when it is not one (no "OggS" pages or no "OpusHead").
pub fn inspect(b: &[u8]) -> Option<VoiceInfo> {
    let mut p = 0usize;
    let mut pre_skip = 0u64;
    let mut granule: Option<u64> = None;
    let mut packets: Vec<usize> = Vec::new();
    let mut current = 0usize;
    let mut head = false;
    while p + 27 <= b.len() && &b[p..p + 4] == b"OggS" {
        let nseg = b[p + 26] as usize;
        if p + 27 + nseg > b.len() {
            break;
        }
        let lacing = &b[p + 27..p + 27 + nseg];
        let data_at = p + 27 + nseg;
        let body: usize = lacing.iter().map(|&x| x as usize).sum();
        if data_at + body > b.len() {
            break;
        }
        if !head {
            if b.len() < data_at + 19 || &b[data_at..data_at + 8] != b"OpusHead" {
                return None;
            }
            head = true;
            pre_skip = u16::from_le_bytes([b[data_at + 10], b[data_at + 11]]) as u64;
        }
        let g = i64::from_le_bytes(b[p + 6..p + 14].try_into().ok()?);
        if g >= 0 {
            granule = Some(g as u64);
        }
        for &l in lacing {
            current += l as usize;
            if l < 255 {
                packets.push(current);
                current = 0;
            }
        }
        p = data_at + body;
    }
    if !head {
        return None;
    }
    let samples = granule?.saturating_sub(pre_skip);
    let seconds = ((samples as f64 / 48_000.0).round() as u32).max(1);
    // The first two packets are the Opus headers. In VBR Opus a louder frame takes more bytes, so the
    // packet sizes draw the shape of the recording without decoding it.
    let audio = packets.get(2..).unwrap_or(&[]);
    Some(VoiceInfo { seconds, waveform: waveform(audio) })
}

fn waveform(sizes: &[usize]) -> Vec<u8> {
    if sizes.is_empty() {
        return vec![0; WAVEFORM_BARS];
    }
    let buckets: Vec<f64> = (0..WAVEFORM_BARS)
        .map(|i| {
            let from = i * sizes.len() / WAVEFORM_BARS;
            let to = ((i + 1) * sizes.len() / WAVEFORM_BARS).max(from + 1).min(sizes.len());
            let part = &sizes[from.min(sizes.len() - 1)..to];
            part.iter().sum::<usize>() as f64 / part.len() as f64
        })
        .collect();
    let lo = buckets.iter().cloned().fold(f64::INFINITY, f64::min);
    let hi = buckets.iter().cloned().fold(0.0, f64::max);
    if hi - lo < 1.0 {
        return vec![if hi > 0.0 { 50 } else { 0 }; WAVEFORM_BARS];
    }
    buckets.iter().map(|v| (((v - lo) / (hi - lo)) * 100.0).round() as u8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_length_and_waveform() {
        let info = inspect(include_bytes!("../tests/fixtures/voice.ogg")).expect("ogg opus");
        assert_eq!(info.seconds, 1); // 0.6 s rounds up to the 1 s minimum
        assert_eq!(info.waveform.len(), WAVEFORM_BARS);
        assert!(info.waveform.iter().all(|&v| v <= 100));
    }

    #[test]
    fn reads_a_browser_recording() {
        // 2.65 s recorded in the web app (Firefox WebM/Opus repacked into Ogg by oggOpus.ts).
        let info = inspect(include_bytes!("../tests/fixtures/voice-browser.ogg")).expect("ogg opus");
        assert_eq!(info.seconds, 3);
        assert_eq!(info.waveform.len(), WAVEFORM_BARS);
    }

    #[test]
    fn rejects_other_files() {
        assert!(inspect(b"").is_none());
        assert!(inspect(&[0x1a, 0x45, 0xdf, 0xa3, 0, 0, 0, 0]).is_none());
        let mut fake = b"OggS".to_vec();
        fake.resize(64, 0);
        assert!(inspect(&fake).is_none());
    }
}
