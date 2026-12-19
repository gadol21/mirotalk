//! Low-latency music/voice Opus SDP tuning matching `public/js/lowLatencyAudio.js`.

pub const MUSIC_OPUS_BITRATE: u32 = 128_000;
pub const MUSIC_OPUS_STEREO_BITRATE: u32 = 256_000;
pub const MUSIC_OPUS_PTIME_MS: u32 = 10;

/// Tune Opus SDP parameters inside the `m=audio` section:
/// - 10 ms frames (`a=ptime:10`, `a=maxptime:10`, `minptime=10`)
/// - 128 kbps mono / 256 kbps stereo at 48 kHz (`maxaveragebitrate`, `cbr=1`)
/// - DTX off (`usedtx=0`) so quiet sustained notes are never cut
/// - In-band FEC off (`useinbandfec=0`) to avoid extra lookahead delay
pub fn apply_music_opus_sdp(sdp: &str) -> String {
    apply_music_opus_sdp_with_options(sdp, false)
}

/// Same as [`apply_music_opus_sdp`], optionally negotiating stereo Opus decoding (`stereo=1;sprop-stereo=1`).
pub fn apply_music_opus_sdp_with_options(sdp: &str, stereo: bool) -> String {
    if sdp.is_empty() {
        return String::new();
    }

    let line_ending = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = sdp.split('\n').map(|l| l.trim_end_matches('\r')).collect();

    let Some(audio_start) = lines.iter().position(|l| l.starts_with("m=audio ")) else {
        return sdp.to_string();
    };
    let audio_end = lines[audio_start + 1..]
        .iter()
        .position(|l| l.starts_with("m="))
        .map(|rel| audio_start + 1 + rel)
        .unwrap_or(lines.len());

    let mut audio_lines: Vec<String> = lines[audio_start..audio_end]
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    let mut opus_pt: Option<String> = None;
    let mut rtpmap_idx: Option<usize> = None;
    for (i, line) in audio_lines.iter().enumerate() {
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            let mut parts = rest.split_whitespace();
            if let (Some(pt), Some(codec)) = (parts.next(), parts.next())
                && codec.to_ascii_lowercase().starts_with("opus/48000")
            {
                opus_pt = Some(pt.to_string());
                rtpmap_idx = Some(i);
                break;
            }
        }
    }

    let (Some(opus_pt), Some(rtpmap_idx)) = (opus_pt, rtpmap_idx) else {
        return sdp.to_string();
    };

    let managed_base = [
        "minptime",
        "maxaveragebitrate",
        "maxplaybackrate",
        "sprop-maxcapturerate",
        "usedtx",
        "cbr",
        "useinbandfec",
    ];

    let fmtp_prefix = format!("a=fmtp:{opus_pt} ");
    let fmtp_idx = audio_lines.iter().position(|l| l.starts_with(&fmtp_prefix));
    let mut params: Vec<String> = match fmtp_idx {
        Some(idx) => audio_lines[idx][fmtp_prefix.len()..]
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .filter(|p| {
                let key = p
                    .split('=')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if managed_base.contains(&key.as_str()) {
                    return false;
                }
                if stereo && (key == "stereo" || key == "sprop-stereo") {
                    return false;
                }
                true
            })
            .map(ToString::to_string)
            .collect(),
        None => Vec::new(),
    };

    let bitrate = if stereo {
        MUSIC_OPUS_STEREO_BITRATE
    } else {
        MUSIC_OPUS_BITRATE
    };

    params.extend([
        format!("minptime={MUSIC_OPUS_PTIME_MS}"),
        format!("maxaveragebitrate={bitrate}"),
        "maxplaybackrate=48000".to_string(),
        "sprop-maxcapturerate=48000".to_string(),
        "usedtx=0".to_string(),
        "useinbandfec=0".to_string(),
        "cbr=1".to_string(),
    ]);
    if stereo {
        params.push("stereo=1".to_string());
        params.push("sprop-stereo=1".to_string());
    }

    let next_fmtp = format!("{fmtp_prefix}{}", params.join(";"));
    if let Some(idx) = fmtp_idx {
        audio_lines[idx] = next_fmtp.clone();
    } else {
        audio_lines.insert(rtpmap_idx + 1, next_fmtp.clone());
    }

    let mut filtered: Vec<String> = Vec::with_capacity(audio_lines.len() + 2);
    let mut insert_pos: Option<usize> = None;
    for line in audio_lines {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("a=ptime:") || lower.starts_with("a=maxptime:") {
            continue;
        }
        let is_fmtp = line == next_fmtp;
        filtered.push(line);
        if is_fmtp {
            insert_pos = Some(filtered.len());
        }
    }

    let ptime = format!("a=ptime:{MUSIC_OPUS_PTIME_MS}");
    let maxptime = format!("a=maxptime:{MUSIC_OPUS_PTIME_MS}");
    if let Some(pos) = insert_pos {
        filtered.insert(pos, maxptime);
        filtered.insert(pos, ptime);
    } else {
        filtered.push(ptime);
        filtered.push(maxptime);
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 2);
    out.extend(lines[..audio_start].iter().map(|s| (*s).to_string()));
    out.extend(filtered);
    out.extend(lines[audio_end..].iter().map(|s| (*s).to_string()));
    out.join(line_ending)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunes_opus_in_audio_section_only() {
        let sample = [
            "v=0",
            "m=audio 9 UDP/TLS/RTP/SAVPF 111",
            "a=rtpmap:111 opus/48000/2",
            "a=fmtp:111 minptime=20;useinbandfec=1;usedtx=1;stereo=1",
            "a=ptime:20",
            "m=video 9 UDP/TLS/RTP/SAVPF 96",
            "a=rtpmap:96 H264/90000",
            "a=ptime:40",
            "",
        ]
        .join("\r\n");

        let tuned = apply_music_opus_sdp(&sample);
        assert!(tuned.contains(
            "a=fmtp:111 stereo=1;minptime=10;maxaveragebitrate=128000;maxplaybackrate=48000;sprop-maxcapturerate=48000;usedtx=0;useinbandfec=0;cbr=1"
        ));
        assert!(tuned.contains("a=ptime:10\r\na=maxptime:10"));
        assert!(!tuned.contains("a=ptime:20"));
        // Video section untouched
        assert!(tuned.contains("a=ptime:40"));
    }

    #[test]
    fn inserts_fmtp_when_absent() {
        let sample = "v=0\nm=audio 9 UDP/TLS/RTP/SAVPF 111\na=rtpmap:111 opus/48000/2\n";
        let tuned = apply_music_opus_sdp(sample);
        assert!(tuned.contains("a=fmtp:111 minptime=10;maxaveragebitrate=128000;"));
        assert!(tuned.contains("a=ptime:10\na=maxptime:10"));
    }

    #[test]
    fn enables_stereo_and_256k_bitrate_when_requested() {
        let sample = "v=0\nm=audio 9 UDP/TLS/RTP/SAVPF 111\na=rtpmap:111 opus/48000/2\na=fmtp:111 stereo=0;minptime=20\n";
        let tuned = apply_music_opus_sdp_with_options(sample, true);
        assert!(tuned.contains("maxaveragebitrate=256000"));
        assert!(tuned.contains("stereo=1;sprop-stereo=1"));
        assert!(!tuned.contains("stereo=0"));
    }
}
