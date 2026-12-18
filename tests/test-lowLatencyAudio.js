'use strict';

const assert = require('assert/strict');
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const sinon = require('sinon');

const {
    LOW_LATENCY_AUDIO_DEFAULTS,
    resolveMusicAudioProfile,
    buildMusicAudioConstraints,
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

describe('Low-latency music audio helpers', () => {
    describe('resolveMusicAudioProfile', () => {
        it('returns music-lesson defaults when server config is missing', () => {
            assert.deepEqual(resolveMusicAudioProfile(null), LOW_LATENCY_AUDIO_DEFAULTS);
            assert.equal(LOW_LATENCY_AUDIO_DEFAULTS.enabled, true);
            assert.equal(LOW_LATENCY_AUDIO_DEFAULTS.opusBitrate, 128000);
            assert.equal(LOW_LATENCY_AUDIO_DEFAULTS.opusPtime, 10);
            assert.equal(LOW_LATENCY_AUDIO_DEFAULTS.opusCbr, true);
            assert.equal(LOW_LATENCY_AUDIO_DEFAULTS.opusFec, false);
            assert.equal(LOW_LATENCY_AUDIO_DEFAULTS.opusDtx, false);
            assert.equal(LOW_LATENCY_AUDIO_DEFAULTS.jitterBufferTargetMs, 10);
        });

        it('clamps out-of-range values and falls back on unsupported ptime', () => {
            const resolved = resolveMusicAudioProfile({
                enabled: false,
                opusBitrate: 9999999,
                opusPtime: 5, // unsupported by libwebrtc
                opusCbr: false,
                opusFec: true,
                opusDtx: true,
                opusStereo: true,
                jitterBufferTargetMs: 500,
            });
            assert.deepEqual(resolved, {
                enabled: false,
                opusBitrate: 510000,
                opusPtime: 10,
                opusCbr: false,
                opusFec: true,
                opusDtx: true,
                opusStereo: true,
                jitterBufferTargetMs: 200,
            });
        });

        it('accepts zero jitterBufferTargetMs and valid ptime values', () => {
            const resolved = resolveMusicAudioProfile({ opusPtime: 20, jitterBufferTargetMs: 0, opusBitrate: 256000 });
            assert.equal(resolved.opusPtime, 20);
            assert.equal(resolved.jitterBufferTargetMs, 0);
            assert.equal(resolved.opusBitrate, 256000);
        });
    });

    describe('buildMusicAudioConstraints', () => {
        it('disables speech processing and requests 48 kHz low-latency capture while preserving deviceId', () => {
            const base = {
                echoCancellation: true,
                autoGainControl: true,
                noiseSuppression: true,
                deviceId: { exact: 'usb-interface-1' },
            };
            const music = buildMusicAudioConstraints(base, { musicMode: true, stereo: false });
            assert.deepEqual(music, {
                echoCancellation: false,
                noiseSuppression: false,
                autoGainControl: false,
                sampleRate: { ideal: 48000 },
                latency: { ideal: 0 },
                channelCount: { ideal: 1 },
                deviceId: { exact: 'usb-interface-1' },
            });
        });

        it('requests 2 channels when stereo is enabled', () => {
            const music = buildMusicAudioConstraints({}, { musicMode: true, stereo: true });
            assert.deepEqual(music.channelCount, { ideal: 2 });
            assert.equal(music.deviceId, undefined);
        });

        it('returns base constraints unchanged when musicMode is false', () => {
            const base = { echoCancellation: true, autoGainControl: true, noiseSuppression: true };
            assert.equal(buildMusicAudioConstraints(base, { musicMode: false }), base);
        });
    });

    describe('applyMusicOpusSdp', () => {
        const sampleSdp = [
            'v=0',
            'o=- 123 2 IN IP4 127.0.0.1',
            'm=audio 9 UDP/TLS/RTP/SAVPF 111 0',
            'a=rtpmap:111 opus/48000/2',
            'a=fmtp:111 minptime=10;useinbandfec=1;usedtx=1',
            'a=ptime:20',
            'a=maxptime:60',
            'm=video 9 UDP/TLS/RTP/SAVPF 96',
            'a=rtpmap:96 VP8/90000',
            'a=ptime:40',
            '',
        ].join('\r\n');

        it('tunes Opus fmtp and sets a=ptime:10 / a=maxptime:10 inside m=audio only', () => {
            const tuned = applyMusicOpusSdp(sampleSdp, LOW_LATENCY_AUDIO_DEFAULTS);
            assert.match(
                tuned,
                /a=fmtp:111 minptime=10;maxaveragebitrate=128000;maxplaybackrate=48000;sprop-maxcapturerate=48000;usedtx=0;useinbandfec=0;cbr=1\r\n/
            );
            assert.match(tuned, /a=ptime:10\r\na=maxptime:10\r\n/);
            // Must not remove a=ptime inside m=video section
            const videoSection = tuned.slice(tuned.indexOf('m=video'));
            assert.match(videoSection, /a=ptime:40/);
            // Idempotent when applied twice
            assert.equal(applyMusicOpusSdp(tuned, LOW_LATENCY_AUDIO_DEFAULTS), tuned);
        });

        it('inserts a=fmtp when absent and supports stereo mode', () => {
            const minimalSdp = ['v=0', 'm=audio 9 UDP/TLS/RTP/SAVPF 111', 'a=rtpmap:111 opus/48000/2', ''].join('\n');
            const tuned = applyMusicOpusSdp(minimalSdp, { opusBitrate: 256000, opusStereo: true, opusFec: true });
            assert.match(
                tuned,
                /a=fmtp:111 minptime=10;maxaveragebitrate=256000;maxplaybackrate=48000;sprop-maxcapturerate=48000;usedtx=0;useinbandfec=1;cbr=1;stereo=1;sprop-stereo=1\n/
            );
            assert.match(tuned, /a=ptime:10\na=maxptime:10\n/);
        });

        it('returns SDP unchanged when no Opus codec is present', () => {
            const pcmuSdp = 'v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 0\r\na=rtpmap:0 PCMU/8000\r\n';
            assert.equal(applyMusicOpusSdp(pcmuSdp, LOW_LATENCY_AUDIO_DEFAULTS), pcmuSdp);
        });
    });

    describe('applyAudioReceiverLatency', () => {
        it('sets jitterBufferTarget in ms and resets it to null', () => {
            const receiver = { jitterBufferTarget: null };
            const applied = applyAudioReceiverLatency(receiver, 10);
            assert.deepEqual(applied, { applied: true, api: 'jitterBufferTarget', value: 10 });
            assert.equal(receiver.jitterBufferTarget, 10);

            const reset = applyAudioReceiverLatency(receiver, null);
            assert.deepEqual(reset, { applied: true, api: 'jitterBufferTarget', value: null });
            assert.equal(receiver.jitterBufferTarget, null);
        });

        it('falls back to playoutDelayHint in seconds when jitterBufferTarget is unavailable', () => {
            const receiver = { playoutDelayHint: null };
            const applied = applyAudioReceiverLatency(receiver, 15);
            assert.deepEqual(applied, { applied: true, api: 'playoutDelayHint', value: 0.015 });
            assert.equal(receiver.playoutDelayHint, 0.015);
        });

        it('returns applied:false without throwing on unsupported receivers', () => {
            assert.deepEqual(applyAudioReceiverLatency({}, 10), { applied: false, api: null, value: null });
        });
    });

    describe('applyAudioSenderParameters', () => {
        it('sets maxBitrate and high network priority on audio sender', async () => {
            const params = { encodings: [{}] };
            const sender = {
                getParameters: sinon.stub().returns(params),
                setParameters: sinon.stub().resolves(),
            };
            const ok = await applyAudioSenderParameters(sender, { enabled: true, opusBitrate: 128000 });
            assert.equal(ok, true);
            assert.equal(params.encodings[0].maxBitrate, 128000);
            assert.equal(params.encodings[0].priority, 'high');
            assert.equal(params.encodings[0].networkPriority, 'high');
        });

        it('retries with maxBitrate only if browser rejects priority fields', async () => {
            const params = { encodings: [{}] };
            const setParameters = sinon.stub();
            setParameters.onFirstCall().rejects(new TypeError('priority unsupported'));
            setParameters.onSecondCall().resolves();
            const sender = { getParameters: () => params, setParameters };

            const ok = await applyAudioSenderParameters(sender, { enabled: true, opusBitrate: 192000 });
            assert.equal(ok, true);
            assert.equal(setParameters.callCount, 2);
            assert.equal(params.encodings[0].maxBitrate, 192000);
            assert.equal(params.encodings[0].priority, undefined);
        });

        it('clears bitrate and priority overrides when disabled', async () => {
            const params = { encodings: [{ maxBitrate: 128000, priority: 'high', networkPriority: 'high' }] };
            const sender = {
                getParameters: () => params,
                setParameters: sinon.stub().resolves(),
            };
            const ok = await applyAudioSenderParameters(sender, { enabled: false });
            assert.equal(ok, true);
            assert.equal(params.encodings[0].maxBitrate, undefined);
            assert.equal(params.encodings[0].priority, undefined);
        });
    });

    describe('getDecoupledAudioStream', () => {
        it('creates a dedicated MediaStream when audio and video share a stream ID', () => {
            const originalMediaStream = global.MediaStream;
            global.MediaStream = class MockMediaStream {
                constructor(tracks) {
                    this.id = 'dedicated-audio';
                    this._tracks = tracks;
                }
                getVideoTracks() {
                    return [];
                }
            };
            try {
                const track = { kind: 'audio', id: 'a1' };
                const shared = { id: 'shared-1', getVideoTracks: () => [{ kind: 'video' }] };
                const separate = { id: 'audio-only-1', getVideoTracks: () => [] };
                const video = { id: 'shared-1' };

                const decoupled = getDecoupledAudioStream(track, shared, video);
                assert.equal(decoupled.id, 'dedicated-audio');
                assert.equal(getDecoupledAudioStream(track, separate, video), separate);
            } finally {
                global.MediaStream = originalMediaStream;
            }
        });
    });

    describe('client.js Music Mode integration', () => {
        function createClientContext(overrides = {}) {
            const context = vm.createContext({
                lsSettings: {
                    music_mode: true,
                    music_mode_user_set: false,
                    mic_noise_suppression: true,
                    mic_noise_suppression_user_set: false,
                },
                lS: { setSettings: sinon.spy() },
                musicAudioProfile: { ...LOW_LATENCY_AUDIO_DEFAULTS },
                isMobileDevice: false,
                isMobileSafari: false,
                isRNNoiseSuppressionSelected: () => false,
                getQueryParam: sinon.stub().returns(null),
                buildMusicAudioConstraints,
                applyMusicOpusSdp,
                applyAudioReceiverLatency,
                applyAudioSenderParameters,
                switchMusicMode: { checked: false },
                switchNoiseSuppression: { checked: true },
                getId: () => null,
                stopNoiseSuppressionPipeline: sinon.spy(),
                syncNoiseSuppressionUI: sinon.spy(),
                changeLocalMicrophone: sinon.stub().resolves(),
                audioInputSelect: { value: 'mic-1' },
                useAudio: true,
                isMicReleasedOnMute: false,
                thereArePeerConnections: () => true,
                peerConnections: {},
                sendToServer: sinon.spy(),
                userLog: sinon.spy(),
                console: { log() {}, warn() {}, error() {} },
                ...overrides,
            });
            for (const name of [
                'isMusicModeActive',
                'applyMusicModeDefault',
                'syncMusicModeUI',
                'getOutgoingSessionDescription',
                'applyLowLatencyAudioToPeers',
                'renegotiatePeerConnections',
                'applyMusicMode',
                'getAudioConstraints',
            ]) {
                vm.runInContext(extractFunction(name), context);
            }
            return context;
        }

        it('enables Music Mode by default and disables RNNoise on startup', () => {
            const ctx = createClientContext();
            ctx.applyMusicModeDefault();
            assert.equal(ctx.lsSettings.music_mode, true);
            assert.equal(ctx.lsSettings.mic_noise_suppression, false);
        });

        it('honors ?musicMode=0 and ?noiseSuppression=1 URL overrides', () => {
            const getQueryParam = sinon.stub().returns(null);
            getQueryParam.withArgs('musicMode').returns('0');
            const ctx = createClientContext({ getQueryParam });
            ctx.applyMusicModeDefault();
            assert.equal(ctx.lsSettings.music_mode, false);

            const nsQuery = sinon.stub().returns(null);
            nsQuery.withArgs('noiseSuppression').returns('1');
            const ctx2 = createClientContext({ getQueryParam: nsQuery });
            ctx2.applyMusicModeDefault();
            assert.equal(ctx2.lsSettings.music_mode, false);
        });

        it('returns raw music constraints from getAudioConstraints when Music Mode is on', () => {
            const ctx = createClientContext();
            const { audio } = ctx.getAudioConstraints('studio-mic');
            assert.equal(audio.echoCancellation, false);
            assert.equal(audio.noiseSuppression, false);
            assert.equal(audio.autoGainControl, false);
            assert.equal(audio.sampleRate.ideal, 48000);
            assert.equal(audio.latency.ideal, 0);
            assert.equal(audio.deviceId.exact, 'studio-mic');
        });

        it('live-toggles Music Mode: stops RNNoise, re-captures mic, tunes peers, and renegotiates SDP', async () => {
            const receiver = { track: { kind: 'audio' }, jitterBufferTarget: null };
            const senderParams = { encodings: [{}] };
            const sender = {
                track: { kind: 'audio' },
                getParameters: () => senderParams,
                setParameters: sinon.stub().resolves(),
            };
            const offer = {
                type: 'offer',
                sdp: 'v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 usedtx=1\r\n',
            };
            const pc = {
                signalingState: 'stable',
                getReceivers: () => [receiver],
                getSenders: () => [sender],
                createOffer: sinon.stub().resolves(offer),
                setLocalDescription: sinon.stub().resolves(),
            };

            const ctx = createClientContext({ peerConnections: { 'peer-1': pc } });
            await ctx.applyMusicMode(true);

            sinon.assert.calledOnce(ctx.stopNoiseSuppressionPipeline);
            sinon.assert.calledOnceWithExactly(ctx.changeLocalMicrophone, 'mic-1');
            assert.equal(receiver.jitterBufferTarget, 10);
            assert.equal(senderParams.encodings[0].maxBitrate, 128000);
            sinon.assert.calledOnce(ctx.sendToServer);
            const relayed = ctx.sendToServer.firstCall.args[1].session_description;
            assert.match(relayed.sdp, /a=ptime:10/);
            assert.match(relayed.sdp, /maxaveragebitrate=128000/);
            assert.match(relayed.sdp, /usedtx=0/);

            // Turning Music Mode off resets jitterBufferTarget and maxBitrate
            await ctx.applyMusicMode(false);
            assert.equal(receiver.jitterBufferTarget, null);
            assert.equal(senderParams.encodings[0].maxBitrate, undefined);
        });
    });
});
