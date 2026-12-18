'use strict';

const assert = require('assert/strict');
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const sinon = require('sinon');

const {
    MUSIC_OPUS_BITRATE,
    MUSIC_OPUS_PTIME,
    MUSIC_JITTER_BUFFER_TARGET_MS,
    applyMusicOpusSdp,
    applyAudioReceiverLatency,
    applyAudioSenderParameters,
    getDecoupledAudioStream,
} = require('../public/js/lowLatencyAudio');

const clientSource = fs.readFileSync(path.join(__dirname, '../public/js/client.js'), 'utf8');

function extractFunction(name) {
    const start = clientSource.search(new RegExp(`^(async )?function ${name}\\(`, 'm'));
    assert.notEqual(start, -1, `${name} not found in client.js`);
    const end = clientSource.indexOf('\n}\n', start);
    assert.notEqual(end, -1, `closing brace for ${name} not found`);
    return clientSource.slice(start, end + 3);
}

describe('Low-latency music audio', () => {
    it('tunes Opus SDP for 10 ms frames, 128 kbps CBR, usedtx=0, useinbandfec=0 inside m=audio only', () => {
        const sdp = [
            'v=0',
            'm=audio 9 UDP/TLS/RTP/SAVPF 111 0',
            'a=rtpmap:111 opus/48000/2',
            'a=fmtp:111 minptime=20;useinbandfec=1;usedtx=1',
            'a=ptime:20',
            'a=maxptime:60',
            'm=video 9 UDP/TLS/RTP/SAVPF 96',
            'a=rtpmap:96 VP8/90000',
            'a=ptime:40',
            '',
        ].join('\r\n');

        const tuned = applyMusicOpusSdp(sdp);
        assert.match(
            tuned,
            new RegExp(
                `a=fmtp:111 minptime=${MUSIC_OPUS_PTIME};maxaveragebitrate=${MUSIC_OPUS_BITRATE};maxplaybackrate=48000;sprop-maxcapturerate=48000;usedtx=0;useinbandfec=0;cbr=1\\r\\n`
            )
        );
        assert.match(tuned, /a=ptime:10\r\na=maxptime:10\r\n/);
        assert.match(tuned.slice(tuned.indexOf('m=video')), /a=ptime:40/);
        assert.equal(applyMusicOpusSdp(tuned), tuned);
    });

    it('inserts a=fmtp when missing and leaves non-Opus SDP untouched', () => {
        const minimal = 'v=0\nm=audio 9 UDP/TLS/RTP/SAVPF 111\na=rtpmap:111 opus/48000/2\n';
        const tuned = applyMusicOpusSdp(minimal);
        assert.match(tuned, /a=fmtp:111 minptime=10;maxaveragebitrate=128000/);
        assert.match(tuned, /a=ptime:10\na=maxptime:10\n/);

        const pcmu = 'v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 0\r\na=rtpmap:0 PCMU/8000\r\n';
        assert.equal(applyMusicOpusSdp(pcmu), pcmu);
    });

    it('sets jitterBufferTarget (ms) or falls back to playoutDelayHint (s)', () => {
        const modern = { jitterBufferTarget: null };
        applyAudioReceiverLatency(modern);
        assert.equal(modern.jitterBufferTarget, MUSIC_JITTER_BUFFER_TARGET_MS);

        const legacy = { playoutDelayHint: null };
        applyAudioReceiverLatency(legacy);
        assert.equal(legacy.playoutDelayHint, MUSIC_JITTER_BUFFER_TARGET_MS / 1000);

        assert.doesNotThrow(() => applyAudioReceiverLatency({}));
    });

    it('applies high bitrate and network priority on audio sender with fallback', async () => {
        const params = { encodings: [{}] };
        const setParameters = sinon.stub();
        setParameters.onFirstCall().rejects(new TypeError('priority unsupported'));
        setParameters.onSecondCall().resolves();

        await applyAudioSenderParameters({ getParameters: () => params, setParameters });
        assert.equal(setParameters.callCount, 2);
        assert.equal(params.encodings[0].maxBitrate, MUSIC_OPUS_BITRATE);
        assert.equal(params.encodings[0].priority, undefined);
    });

    it('decouples audio from any shared video MediaStream', () => {
        const originalMediaStream = global.MediaStream;
        global.MediaStream = class MockMediaStream {
            constructor(tracks) {
                this.id = 'audio-only';
                this._tracks = tracks;
            }
            getVideoTracks() {
                return [];
            }
        };
        try {
            const track = { kind: 'audio' };
            const shared = { id: 'same', getVideoTracks: () => [{ kind: 'video' }] };
            const separate = { id: 'mic-only', getVideoTracks: () => [] };
            assert.equal(getDecoupledAudioStream(track, shared, { id: 'same' }).id, 'audio-only');
            assert.equal(getDecoupledAudioStream(track, separate, { id: 'same' }), separate);
        } finally {
            global.MediaStream = originalMediaStream;
        }
    });

    it('getAudioConstraints always disables echoCancellation, noiseSuppression, and autoGainControl', () => {
        const context = vm.createContext({
            isMobileDevice: false,
            isMobileSafari: false,
        });
        vm.runInContext(extractFunction('getAudioConstraints'), context);
        const { audio } = context.getAudioConstraints('usb-mic');
        assert.equal(audio.echoCancellation, false);
        assert.equal(audio.noiseSuppression, false);
        assert.equal(audio.autoGainControl, false);
        assert.equal(audio.sampleRate.ideal, 48000);
        assert.equal(audio.latency.ideal, 0);
        assert.equal(audio.deviceId.exact, 'usb-mic');
    });
});
