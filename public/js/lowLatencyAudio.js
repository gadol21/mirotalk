'use strict';

// Low-latency, studio-quality audio helpers for music & voice lessons.
// Loaded before client.js in the browser and exported for Node/Mocha unit tests.

const OPUS_SUPPORTED_PTIMES = [10, 20, 40, 60];

const LOW_LATENCY_AUDIO_DEFAULTS = {
    enabled: true,
    opusBitrate: 128000,
    opusPtime: 10,
    opusCbr: true,
    opusFec: false,
    opusDtx: false,
    opusStereo: false,
    jitterBufferTargetMs: 10,
};

function clampNumber(value, min, max, fallback) {
    const num = Number(value);
    if (!Number.isFinite(num)) return fallback;
    return Math.min(max, Math.max(min, num));
}

/**
 * Resolve server-side music/low-latency audio configuration with safe defaults.
 * @param {object|null|undefined} serverConfig config.conference.musicAudio
 * @returns {object}
 */
function resolveMusicAudioProfile(serverConfig) {
    const cfg = serverConfig && typeof serverConfig === 'object' ? serverConfig : {};
    const flag = (value, def) => (typeof value === 'boolean' ? value : def);
    const ptime = parseInt(cfg.opusPtime, 10);

    return {
        enabled: flag(cfg.enabled, LOW_LATENCY_AUDIO_DEFAULTS.enabled),
        opusBitrate: Math.round(clampNumber(cfg.opusBitrate, 32000, 510000, LOW_LATENCY_AUDIO_DEFAULTS.opusBitrate)),
        opusPtime: OPUS_SUPPORTED_PTIMES.includes(ptime) ? ptime : LOW_LATENCY_AUDIO_DEFAULTS.opusPtime,
        opusCbr: flag(cfg.opusCbr, LOW_LATENCY_AUDIO_DEFAULTS.opusCbr),
        opusFec: flag(cfg.opusFec, LOW_LATENCY_AUDIO_DEFAULTS.opusFec),
        opusDtx: flag(cfg.opusDtx, LOW_LATENCY_AUDIO_DEFAULTS.opusDtx),
        opusStereo: flag(cfg.opusStereo, LOW_LATENCY_AUDIO_DEFAULTS.opusStereo),
        jitterBufferTargetMs: Math.round(
            clampNumber(cfg.jitterBufferTargetMs, 0, 200, LOW_LATENCY_AUDIO_DEFAULTS.jitterBufferTargetMs)
        ),
    };
}

/**
 * Build raw, unprocessed getUserMedia audio constraints for music/voice lessons.
 * Uses { ideal } for sampleRate/latency/channelCount so mobile Safari and Android
 * never reject capture with OverconstrainedError.
 * @param {object} baseConstraints existing getUserMedia audio constraints object
 * @param {object} [options]
 * @param {boolean} [options.musicMode=true]
 * @param {boolean} [options.stereo=false]
 * @returns {object}
 */
function buildMusicAudioConstraints(baseConstraints = {}, options = {}) {
    if (!options.musicMode) return baseConstraints;
    const constraints = {
        echoCancellation: false,
        noiseSuppression: false,
        autoGainControl: false,
        sampleRate: { ideal: 48000 },
        latency: { ideal: 0 },
        channelCount: { ideal: options.stereo ? 2 : 1 },
    };
    if (baseConstraints && baseConstraints.deviceId !== undefined) {
        constraints.deviceId = baseConstraints.deviceId;
    }
    return constraints;
}

/**
 * Tune Opus SDP parameters inside the m=audio section for low-latency, high-fidelity audio:
 * - minptime / a=ptime / a=maxptime (10 ms frames — lowest libwebrtc supports)
 * - maxaveragebitrate (e.g. 128000 bps) + 48 kHz capture/playback
 * - usedtx=0 (preserve sustained/quiet notes)
 * - cbr=1 (constant bitrate)
 * - useinbandfec=0 (avoid extra FEC lookahead delay on clean links)
 * - optional stereo=1 / sprop-stereo=1
 *
 * @param {string} sdp
 * @param {object} [options]
 * @returns {string}
 */
function applyMusicOpusSdp(sdp, options = {}) {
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

    const profile = resolveMusicAudioProfile(options);
    const managedKeys = new Set([
        'minptime',
        'maxaveragebitrate',
        'maxplaybackrate',
        'sprop-maxcapturerate',
        'usedtx',
        'cbr',
        'useinbandfec',
        'stereo',
        'sprop-stereo',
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
        `minptime=${profile.opusPtime}`,
        `maxaveragebitrate=${profile.opusBitrate}`,
        'maxplaybackrate=48000',
        'sprop-maxcapturerate=48000',
        `usedtx=${profile.opusDtx ? 1 : 0}`,
        `useinbandfec=${profile.opusFec ? 1 : 0}`,
    ];
    if (profile.opusCbr) musicParams.push('cbr=1');
    if (profile.opusStereo) {
        musicParams.push('stereo=1');
        musicParams.push('sprop-stereo=1');
    }

    const nextFmtpLine = fmtpPrefix + [...existingParams, ...musicParams].join(';');
    if (fmtpIdx !== -1) {
        audioLines[fmtpIdx] = nextFmtpLine;
    } else {
        fmtpIdx = rtpmapIdx + 1;
        audioLines.splice(fmtpIdx, 0, nextFmtpLine);
    }

    // Remove any existing a=ptime / a=maxptime lines in the audio section and set ours cleanly
    const filteredAudioLines = [];
    let insertPos = -1;
    for (let i = 0; i < audioLines.length; i++) {
        const line = audioLines[i];
        if (/^a=(max)?ptime:/i.test(line)) continue;
        filteredAudioLines.push(line);
        if (line === nextFmtpLine) {
            insertPos = filteredAudioLines.length;
        }
    }
    const ptimeLines = [`a=ptime:${profile.opusPtime}`, `a=maxptime:${profile.opusPtime}`];
    if (insertPos !== -1) {
        filteredAudioLines.splice(insertPos, 0, ...ptimeLines);
    } else {
        filteredAudioLines.push(...ptimeLines);
    }

    return [...lines.slice(0, audioStart), ...filteredAudioLines, ...lines.slice(audioEnd)].join(lineEnding);
}

/**
 * Configure receive-side jitter buffer target on an audio RTCRtpReceiver.
 * Pass null/undefined for targetMs to restore default browser adaptive buffering.
 * @param {RTCRtpReceiver} receiver
 * @param {number|null|undefined} targetMs
 * @returns {{ applied: boolean, api: string|null, value: number|null }}
 */
function applyAudioReceiverLatency(receiver, targetMs) {
    if (!receiver || typeof receiver !== 'object') {
        return { applied: false, api: null, value: null };
    }

    const reset = targetMs === null || targetMs === undefined;
    const clampedMs = reset
        ? null
        : Math.round(clampNumber(targetMs, 0, 200, LOW_LATENCY_AUDIO_DEFAULTS.jitterBufferTargetMs));

    try {
        if ('jitterBufferTarget' in receiver) {
            receiver.jitterBufferTarget = clampedMs;
            return { applied: true, api: 'jitterBufferTarget', value: clampedMs };
        }
        if ('playoutDelayHint' in receiver) {
            const seconds = clampedMs === null ? null : clampedMs / 1000;
            receiver.playoutDelayHint = seconds;
            return { applied: true, api: 'playoutDelayHint', value: seconds };
        }
    } catch (err) {
        console.warn('[LowLatencyAudio] Failed to set receiver jitter buffer target:', err);
    }

    return { applied: false, api: null, value: null };
}

/**
 * Configure audio RTCRtpSender encoding parameters (maxBitrate + high priority)
 * so browsers ramp Opus bitrate up to the music target and request QoS priority.
 * @param {RTCRtpSender} sender
 * @param {object} [options]
 * @param {boolean} [options.enabled=true]
 * @param {number} [options.opusBitrate=128000]
 * @returns {Promise<boolean>}
 */
async function applyAudioSenderParameters(sender, options = {}) {
    if (!sender || typeof sender.getParameters !== 'function' || typeof sender.setParameters !== 'function') {
        return false;
    }

    const enabled = options.enabled !== false;
    const opusBitrate = Math.round(
        clampNumber(options.opusBitrate, 32000, 510000, LOW_LATENCY_AUDIO_DEFAULTS.opusBitrate)
    );

    try {
        const params = sender.getParameters() || {};
        if (!Array.isArray(params.encodings) || params.encodings.length === 0) {
            params.encodings = [{}];
        }

        if (enabled) {
            params.encodings[0].maxBitrate = opusBitrate;
            params.encodings[0].priority = 'high';
            params.encodings[0].networkPriority = 'high';
        } else {
            delete params.encodings[0].maxBitrate;
            delete params.encodings[0].priority;
            delete params.encodings[0].networkPriority;
        }

        try {
            await sender.setParameters(params);
            return true;
        } catch (priorityErr) {
            // Some browsers reject priority/networkPriority fields; retry with maxBitrate only
            delete params.encodings[0].priority;
            delete params.encodings[0].networkPriority;
            await sender.setParameters(params);
            return true;
        }
    } catch (err) {
        console.warn('[LowLatencyAudio] Failed to apply audio sender parameters:', err);
        return false;
    }
}

/**
 * Ensure the audio track is sent in its own dedicated MediaStream that never shares
 * a stream ID with the camera video stream, preventing WebRTC A/V lip-sync from
 * delaying audio to match video encode/decode latency.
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
        LOW_LATENCY_AUDIO_DEFAULTS,
        OPUS_SUPPORTED_PTIMES,
        resolveMusicAudioProfile,
        buildMusicAudioConstraints,
        applyMusicOpusSdp,
        applyAudioReceiverLatency,
        applyAudioSenderParameters,
        getDecoupledAudioStream,
    };
}
