'use strict';

// Always-on low-latency, studio-quality audio settings for music & voice lessons.

const MUSIC_OPUS_BITRATE = 128000;
const MUSIC_OPUS_PTIME = 10;
const MUSIC_JITTER_BUFFER_TARGET_MS = 10;

/**
 * Tune Opus SDP parameters inside m=audio for low-latency music/voice lessons:
 * - 10 ms Opus frames (a=ptime:10, a=maxptime:10, minptime=10)
 * - 128 kbps constant bitrate at 48 kHz (maxaveragebitrate, cbr=1)
 * - DTX off (usedtx=0) so quiet/sustained singing notes are never cut
 * - In-band FEC off (useinbandfec=0) to avoid extra lookahead delay
 * @param {string} sdp
 * @returns {string}
 */
function applyMusicOpusSdp(sdp) {
    if (typeof sdp !== 'string' || !sdp) return sdp;

    const lineEnding = sdp.includes('\r\n') ? '\r\n' : '\n';
    const lines = sdp.split(/\r?\n/);

    const audioStart = lines.findIndex((line) => line.startsWith('m=audio '));
    if (audioStart === -1) return sdp;

    let audioEnd = lines.length;
    for (let i = audioStart + 1; i < lines.length; i++) {
        if (lines[i].startsWith('m=')) {
            audioEnd = i;
            break;
        }
    }

    const audioLines = lines.slice(audioStart, audioEnd);
    let opusPt = null;
    let rtpmapIdx = -1;
    for (let i = 0; i < audioLines.length; i++) {
        const match = audioLines[i].match(/^a=rtpmap:(\d+) opus\/48000/i);
        if (match) {
            opusPt = match[1];
            rtpmapIdx = i;
            break;
        }
    }
    if (!opusPt) return sdp;

    const managedKeys = new Set([
        'minptime',
        'maxaveragebitrate',
        'maxplaybackrate',
        'sprop-maxcapturerate',
        'usedtx',
        'cbr',
        'useinbandfec',
    ]);

    const fmtpPrefix = `a=fmtp:${opusPt} `;
    let fmtpIdx = audioLines.findIndex((line) => line.startsWith(fmtpPrefix));
    const existingParams =
        fmtpIdx !== -1
            ? audioLines[fmtpIdx]
                  .slice(fmtpPrefix.length)
                  .split(';')
                  .map((p) => p.trim())
                  .filter((p) => {
                      if (!p) return false;
                      const eqIdx = p.indexOf('=');
                      const key = (eqIdx === -1 ? p : p.slice(0, eqIdx)).trim().toLowerCase();
                      return !managedKeys.has(key);
                  })
            : [];

    const musicParams = [
        `minptime=${MUSIC_OPUS_PTIME}`,
        `maxaveragebitrate=${MUSIC_OPUS_BITRATE}`,
        'maxplaybackrate=48000',
        'sprop-maxcapturerate=48000',
        'usedtx=0',
        'useinbandfec=0',
        'cbr=1',
    ];

    const nextFmtpLine = fmtpPrefix + [...existingParams, ...musicParams].join(';');
    if (fmtpIdx !== -1) {
        audioLines[fmtpIdx] = nextFmtpLine;
    } else {
        audioLines.splice(rtpmapIdx + 1, 0, nextFmtpLine);
    }

    const filteredAudioLines = [];
    let insertPos = -1;
    for (const line of audioLines) {
        if (/^a=(max)?ptime:/i.test(line)) continue;
        filteredAudioLines.push(line);
        if (line === nextFmtpLine) {
            insertPos = filteredAudioLines.length;
        }
    }
    const ptimeLines = [`a=ptime:${MUSIC_OPUS_PTIME}`, `a=maxptime:${MUSIC_OPUS_PTIME}`];
    if (insertPos !== -1) {
        filteredAudioLines.splice(insertPos, 0, ...ptimeLines);
    } else {
        filteredAudioLines.push(...ptimeLines);
    }

    return [...lines.slice(0, audioStart), ...filteredAudioLines, ...lines.slice(audioEnd)].join(lineEnding);
}

/**
 * Set a low receive-side jitter buffer target (10 ms) on Chromium browsers.
 * @param {RTCRtpReceiver} receiver
 */
function applyAudioReceiverLatency(receiver) {
    if (!receiver || typeof receiver !== 'object') return;
    try {
        if ('jitterBufferTarget' in receiver) {
            receiver.jitterBufferTarget = MUSIC_JITTER_BUFFER_TARGET_MS;
        } else if ('playoutDelayHint' in receiver) {
            receiver.playoutDelayHint = MUSIC_JITTER_BUFFER_TARGET_MS / 1000;
        }
    } catch (err) {
        console.warn('[LowLatencyAudio] Failed to set receiver jitter buffer target:', err);
    }
}

/**
 * Configure audio RTCRtpSender for high-bitrate music and high QoS priority.
 * @param {RTCRtpSender} sender
 */
async function applyAudioSenderParameters(sender) {
    if (!sender || typeof sender.getParameters !== 'function' || typeof sender.setParameters !== 'function') return;
    try {
        const params = sender.getParameters() || {};
        if (!Array.isArray(params.encodings) || params.encodings.length === 0) {
            params.encodings = [{}];
        }
        params.encodings[0].maxBitrate = MUSIC_OPUS_BITRATE;
        params.encodings[0].priority = 'high';
        params.encodings[0].networkPriority = 'high';
        try {
            await sender.setParameters(params);
        } catch (priorityErr) {
            delete params.encodings[0].priority;
            delete params.encodings[0].networkPriority;
            await sender.setParameters(params);
        }
    } catch (err) {
        console.warn('[LowLatencyAudio] Failed to apply audio sender parameters:', err);
    }
}

/**
 * Ensure the audio track is sent on its own MediaStream (separate from video)
 * so WebRTC A/V lip-sync never delays audio to wait for video frames.
 * @param {MediaStreamTrack} audioTrack
 * @param {MediaStream|null|undefined} audioStream
 * @param {MediaStream|null|undefined} videoStream
 * @returns {MediaStream}
 */
function getDecoupledAudioStream(audioTrack, audioStream, videoStream) {
    const sharesVideoStream =
        !audioStream ||
        (videoStream && audioStream.id === videoStream.id) ||
        (typeof audioStream.getVideoTracks === 'function' && audioStream.getVideoTracks().length > 0);
    if (sharesVideoStream && typeof MediaStream === 'function') {
        return new MediaStream([audioTrack]);
    }
    return audioStream;
}

if (typeof module !== 'undefined' && module.exports) {
    module.exports = {
        MUSIC_OPUS_BITRATE,
        MUSIC_OPUS_PTIME,
        MUSIC_JITTER_BUFFER_TARGET_MS,
        applyMusicOpusSdp,
        applyAudioReceiverLatency,
        applyAudioSenderParameters,
        getDecoupledAudioStream,
    };
}
