'use strict';

const tauriCore = window.__TAURI__?.core;
const tauriEvent = window.__TAURI__?.event;

const invoke = (cmd, args = {}) => {
  if (!tauriCore) return Promise.reject(new Error('Tauri runtime not available'));
  return tauriCore.invoke(cmd, args);
};

const els = {
  liveStatus: document.getElementById('liveStatus'),
  lobbyView: document.getElementById('lobbyView'),
  roomView: document.getElementById('roomView'),
  joinForm: document.getElementById('joinForm'),
  serverUrlInput: document.getElementById('serverUrlInput'),
  roomInput: document.getElementById('roomInput'),
  nameInput: document.getElementById('nameInput'),
  lobbyExclusiveToggle: document.getElementById('lobbyExclusiveToggle'),
  lobbySettingsBtn: document.getElementById('lobbySettingsBtn'),
  lobbyError: document.getElementById('lobbyError'),
  roomTitle: document.getElementById('roomTitle'),
  connectionDot: document.getElementById('connectionDot'),
  connectionText: document.getElementById('connectionText'),
  audioModeBadge: document.getElementById('audioModeBadge'),
  jitterBadge: document.getElementById('jitterBadge'),
  micMeterFill: document.getElementById('micMeterFill'),
  micDbBadge: document.getElementById('micDbBadge'),
  videoGrid: document.getElementById('videoGrid'),
  localVideoImg: document.getElementById('localVideoImg'),
  localAvatar: document.getElementById('localAvatar'),
  localInitials: document.getElementById('localInitials'),
  localNameBadge: document.getElementById('localNameBadge'),
  localMuteBadge: document.getElementById('localMuteBadge'),
  callToolbar: document.getElementById('callToolbar'),
  btnMic: document.getElementById('btnMic'),
  btnCam: document.getElementById('btnCam'),
  btnCopyLink: document.getElementById('btnCopyLink'),
  btnMusic: document.getElementById('btnMusic'),
  btnChat: document.getElementById('btnChat'),
  btnSettings: document.getElementById('btnSettings'),
  btnLeave: document.getElementById('btnLeave'),
  musicBar: document.getElementById('musicBar'),
  musicLoadForm: document.getElementById('musicLoadForm'),
  musicUrlInput: document.getElementById('musicUrlInput'),
  btnMusicLoad: document.getElementById('btnMusicLoad'),
  btnMusicCloseBar: document.getElementById('btnMusicCloseBar'),
  musicSearchStatus: document.getElementById('musicSearchStatus'),
  musicSearchResults: document.getElementById('musicSearchResults'),
  musicStatusRow: document.getElementById('musicStatusRow'),
  musicStatus: document.getElementById('musicStatus'),
  btnYoutubeSignIn: document.getElementById('btnYoutubeSignIn'),
  musicPlayerRow: document.getElementById('musicPlayerRow'),
  btnMusicPlayPause: document.getElementById('btnMusicPlayPause'),
  musicPlayIcon: document.getElementById('musicPlayIcon'),
  musicPauseIcon: document.getElementById('musicPauseIcon'),
  btnMusicBack5: document.getElementById('btnMusicBack5'),
  musicTrackTitle: document.getElementById('musicTrackTitle'),
  musicTimeCurrent: document.getElementById('musicTimeCurrent'),
  musicSeekSlider: document.getElementById('musicSeekSlider'),
  musicTimeTotal: document.getElementById('musicTimeTotal'),
  musicVolumeSlider: document.getElementById('musicVolumeSlider'),
  musicVolumeVal: document.getElementById('musicVolumeVal'),
  btnMusicStop: document.getElementById('btnMusicStop'),
  chatDrawer: document.getElementById('chatDrawer'),
  closeChatBtn: document.getElementById('closeChatBtn'),
  chatMessages: document.getElementById('chatMessages'),
  chatForm: document.getElementById('chatForm'),
  chatInput: document.getElementById('chatInput'),
  settingsDialog: document.getElementById('settingsDialog'),
  settingsForm: document.getElementById('settingsForm'),
  micSelect: document.getElementById('micSelect'),
  inputChannelSelect: document.getElementById('inputChannelSelect'),
  micGainSlider: document.getElementById('micGainSlider'),
  micGainVal: document.getElementById('micGainVal'),
  settingsMicMeterFill: document.getElementById('settingsMicMeterFill'),
  settingsMicDbVal: document.getElementById('settingsMicDbVal'),
  speakerSelect: document.getElementById('speakerSelect'),
  cameraSelect: document.getElementById('cameraSelect'),
  exclusiveToggle: document.getElementById('exclusiveToggle'),
  volumeSlider: document.getElementById('volumeSlider'),
  volumeVal: document.getElementById('volumeVal'),
  jitterSlider: document.getElementById('jitterSlider'),
  jitterVal: document.getElementById('jitterVal'),
  ytAuthStatusTitle: document.getElementById('ytAuthStatusTitle'),
  ytAuthStatusHint: document.getElementById('ytAuthStatusHint'),
  btnSettingsYtSignIn: document.getElementById('btnSettingsYtSignIn'),
  btnSettingsYtSignOut: document.getElementById('btnSettingsYtSignOut'),
  refreshDevicesBtn: document.getElementById('refreshDevicesBtn'),
  toast: document.getElementById('toast'),
};

let settings = {
  server_url: 'https://meet.nuritagami.com',
  room_id: '',
  peer_name: 'Teacher',
  mic_device_id: null,
  speaker_device_id: null,
  camera_device_id: null,
  wasapi_exclusive: true,
  input_channel_mode: 'auto',
  mic_gain_db: 0,
  jitter_buffer_ms: 10,
  audio_enabled: true,
  video_enabled: true,
  output_volume: 1.0,
  music_volume: 0.5,
};

const remotePeers = new Map();
let toastTimer = null;
let musicState = {
  status: 'idle',
  status_message: null,
  title: null,
  artist: null,
  position_secs: 0,
  duration_secs: 0,
  buffered_secs: 0,
  buffering: false,
  volume: 0.5,
  needs_auth: false,
};
let isMusicSeeking = false;
let musicVolTimer = null;
let musicSearchReqId = 0;
let isMusicSearching = false;

function announce(msg) {
  els.liveStatus.textContent = msg;
}

function showToast(msg) {
  els.toast.textContent = msg;
  els.toast.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    els.toast.hidden = true;
  }, 2800);
}

function initialsOf(name) {
  return (name || 'P')
    .trim()
    .split(/\s+/)
    .slice(0, 2)
    .map((p) => p[0]?.toUpperCase() || '')
    .join('');
}

function syncGridLayout() {
  els.videoGrid.classList.toggle('single', remotePeers.size === 0);
}

function ensurePeerTile(peerId, peerName) {
  if (remotePeers.has(peerId)) return remotePeers.get(peerId);

  const tile = document.createElement('article');
  tile.className = 'video-tile';
  tile.dataset.peerId = peerId;

  const img = document.createElement('img');
  img.className = 'video-frame';
  img.alt = `${peerName} video`;
  img.hidden = true;

  const avatar = document.createElement('div');
  avatar.className = 'avatar-placeholder';
  const circle = document.createElement('span');
  circle.textContent = initialsOf(peerName);
  const hint = document.createElement('p');
  hint.className = 'avatar-hint';
  hint.textContent = 'Connecting video...';
  avatar.append(circle, hint);

  const footer = document.createElement('div');
  footer.className = 'tile-footer';
  const namePill = document.createElement('span');
  namePill.className = 'name-pill';
  namePill.textContent = peerName;
  const mutePill = document.createElement('span');
  mutePill.className = 'mute-pill';
  mutePill.textContent = 'Muted';
  mutePill.hidden = true;
  footer.append(namePill, mutePill);

  tile.append(img, avatar, footer);
  els.videoGrid.appendChild(tile);

  const entry = { tile, img, avatar, hint, namePill, mutePill };
  remotePeers.set(peerId, entry);
  syncGridLayout();
  return entry;
}

function removePeerTile(peerId) {
  const entry = remotePeers.get(peerId);
  if (!entry) return;
  entry.tile.remove();
  remotePeers.delete(peerId);
  syncGridLayout();
}

function fillSelect(selectEl, items, selectedId, defaultLabel) {
  selectEl.replaceChildren();
  const def = document.createElement('option');
  def.value = '';
  def.textContent = defaultLabel;
  selectEl.appendChild(def);
  for (const item of items) {
    const opt = document.createElement('option');
    opt.value = item.id;
    opt.textContent = item.is_default ? `${item.name} (System Default)` : item.name;
    if (selectedId && selectedId === item.id) opt.selected = true;
    selectEl.appendChild(opt);
  }
}

function renderYoutubeAuthStatus(status) {
  const signedIn = !!status?.signed_in;
  const hasCookies = !!status?.has_cookies;
  els.ytAuthStatusTitle.classList.toggle('is-signed-in', signedIn);
  if (signedIn) {
    els.ytAuthStatusTitle.textContent = 'Signed in to YouTube';
    els.ytAuthStatusHint.textContent = 'Saved cookies will be used automatically when loading backing tracks.';
    els.btnSettingsYtSignIn.textContent = 'Sign in again';
    els.btnSettingsYtSignOut.hidden = false;
  } else if (hasCookies) {
    els.ytAuthStatusTitle.textContent = 'YouTube session saved (not signed in)';
    els.ytAuthStatusHint.textContent = 'Sign in with a Google account if YouTube asks to verify you are not a bot.';
    els.btnSettingsYtSignIn.textContent = 'Sign in to YouTube';
    els.btnSettingsYtSignOut.hidden = false;
  } else {
    els.ytAuthStatusTitle.textContent = 'Not signed in';
    els.ytAuthStatusHint.textContent = 'Sign in ahead of your lesson to avoid YouTube bot checks when loading tracks.';
    els.btnSettingsYtSignIn.textContent = 'Sign in to YouTube';
    els.btnSettingsYtSignOut.hidden = true;
  }
}

async function refreshYoutubeAuthStatus() {
  try {
    const status = await invoke('get_youtube_auth_status');
    renderYoutubeAuthStatus(status);
  } catch {
    renderYoutubeAuthStatus({ signed_in: false, has_cookies: false });
  }
}

async function refreshDevices() {
  try {
    const inv = await invoke('get_devices');
    fillSelect(els.micSelect, inv.microphones || [], settings.mic_device_id, 'System Default Microphone');
    fillSelect(els.speakerSelect, inv.speakers || [], settings.speaker_device_id, 'System Default Speaker');
    fillSelect(els.cameraSelect, inv.cameras || [], settings.camera_device_id, 'Default Webcam');
  } catch (err) {
    showToast(`Device scan failed: ${err}`);
  }
}

function formatGainDb(db) {
  const val = Math.round(Number(db) || 0);
  return val > 0 ? `+${val} dB` : `${val} dB`;
}

function formatRateKhz(rate) {
  if (!rate) return '?k';
  const khz = rate / 1000;
  return Number.isInteger(khz) ? `${khz}k` : `${khz.toFixed(1)}k`;
}

function formatModeLabel(st) {
  if (!st || st.mode === 'inactive') return 'OFF';
  if (st.mode === 'exclusive') return 'EXCL';
  return st.raw_mode ? 'SHARED RAW' : 'SHARED';
}

function hydrateForms() {
  els.serverUrlInput.value = settings.server_url;
  els.roomInput.value = settings.room_id;
  els.nameInput.value = settings.peer_name;
  els.lobbyExclusiveToggle.checked = !!settings.wasapi_exclusive;
  els.exclusiveToggle.checked = !!settings.wasapi_exclusive;
  els.inputChannelSelect.value = settings.input_channel_mode || 'auto';
  const gainDb = Math.round(settings.mic_gain_db ?? 0);
  els.micGainSlider.value = String(gainDb);
  els.micGainVal.textContent = formatGainDb(gainDb);
  const volPct = Math.round((settings.output_volume ?? 1.0) * 100);
  els.volumeSlider.value = String(volPct);
  els.volumeVal.textContent = `${volPct}%`;
  els.jitterSlider.value = String(settings.jitter_buffer_ms ?? 10);
  els.jitterVal.textContent = `${settings.jitter_buffer_ms ?? 10} ms`;
  els.btnMic.setAttribute('aria-pressed', String(!!settings.audio_enabled));
  els.btnCam.setAttribute('aria-pressed', String(!!settings.video_enabled));
  els.localMuteBadge.hidden = !!settings.audio_enabled;
  const musicVolPct = Math.round((settings.music_volume ?? 0.5) * 100);
  els.musicVolumeSlider.value = String(musicVolPct);
  els.musicVolumeVal.textContent = `${musicVolPct}%`;
}

function formatTrackTime(secs) {
  const total = Math.max(0, Math.floor(Number(secs) || 0));
  const m = Math.floor(total / 60);
  const s = String(total % 60).padStart(2, '0');
  return `${m}:${s}`;
}

function isYouTubeUrl(text) {
  const s = (text || '').trim().toLowerCase();
  return /^(https?:\/\/)?(www\.|m\.|music\.)?(youtube\.com|youtu\.be)\//.test(s);
}

function setMusicSearchStatus(msg, isError = false) {
  if (!msg) {
    els.musicSearchStatus.hidden = true;
    els.musicSearchStatus.textContent = '';
    els.musicSearchStatus.classList.remove('is-error');
    return;
  }
  els.musicSearchStatus.textContent = msg;
  els.musicSearchStatus.classList.toggle('is-error', isError);
  els.musicSearchStatus.hidden = false;
}

function clearMusicSearchResults() {
  els.musicSearchResults.replaceChildren();
  els.musicSearchResults.hidden = true;
}

function renderMusicSearchResults(items) {
  els.musicSearchResults.replaceChildren();
  if (!Array.isArray(items) || items.length === 0) {
    els.musicSearchResults.hidden = true;
    setMusicSearchStatus('No songs found. Try another search.');
    return;
  }
  setMusicSearchStatus(null);
  for (const item of items) {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'music-result-item';
    btn.setAttribute('role', 'option');

    const textCol = document.createElement('span');
    textCol.className = 'music-result-text';

    const title = document.createElement('span');
    title.className = 'music-result-title';
    title.textContent = item.title;
    textCol.appendChild(title);

    if (item.artist) {
      const artist = document.createElement('span');
      artist.className = 'music-result-artist';
      artist.textContent = item.artist;
      textCol.appendChild(artist);
    }

    const dur = document.createElement('span');
    dur.className = 'music-result-dur';
    dur.textContent = item.duration_secs ? formatTrackTime(item.duration_secs) : '';

    btn.append(textCol, dur);
    btn.addEventListener('click', async () => {
      musicSearchReqId += 1;
      clearMusicSearchResults();
      setMusicSearchStatus(null);
      els.musicUrlInput.value = '';
      try {
        await invoke('music_load', { url: item.url });
      } catch (err) {
        renderMusicState({ status: 'error', status_message: String(err) });
      }
    });
    els.musicSearchResults.appendChild(btn);
  }
  els.musicSearchResults.hidden = false;
}

function renderMusicState(ev) {
  musicState = { ...musicState, ...ev };
  const status = musicState.status || 'idle';
  const hasTrack = Boolean(musicState.title);
  const isPlaying = status === 'playing';
  const isLoading = status === 'loading';
  const isError = status === 'error';
  const isBuffering = isPlaying && !!musicState.buffering;

  els.btnMusic.classList.toggle('is-playing', isPlaying);
  els.btnMusicLoad.disabled = isLoading || isMusicSearching;

  if (isLoading || isError || isBuffering) {
    els.musicStatus.textContent = isBuffering
      ? 'Buffering...'
      : musicState.status_message || (isLoading ? 'Loading...' : 'Could not load track.');
    els.musicStatus.classList.toggle('is-error', isError);
    els.btnYoutubeSignIn.hidden = !musicState.needs_auth;
    els.musicStatusRow.hidden = false;
  } else {
    els.musicStatusRow.hidden = true;
    els.btnYoutubeSignIn.hidden = true;
    els.musicStatus.classList.remove('is-error');
  }

  els.musicPlayerRow.hidden = !hasTrack;
  if (hasTrack) {
    const label = musicState.artist ? `${musicState.artist} — ${musicState.title}` : musicState.title;
    els.musicTrackTitle.textContent = label;
    els.musicTrackTitle.title = label;
    // SVGElement has no `.hidden` DOM property; toggle the `hidden` attribute directly.
    els.musicPlayIcon.toggleAttribute('hidden', isPlaying);
    els.musicPauseIcon.toggleAttribute('hidden', !isPlaying);
    els.btnMusicPlayPause.setAttribute('aria-label', isPlaying ? 'Pause track' : 'Play track');
    els.btnMusicPlayPause.title = isPlaying ? 'Pause' : 'Play';

    const dur = Math.max(0, Number(musicState.duration_secs) || 0);
    els.musicSeekSlider.max = String(dur > 0 ? dur : 100);
    els.musicTimeTotal.textContent = formatTrackTime(dur);
    if (!isMusicSeeking) {
      const pos = Math.min(dur, Math.max(0, Number(musicState.position_secs) || 0));
      els.musicSeekSlider.value = String(pos);
      els.musicTimeCurrent.textContent = formatTrackTime(pos);
    }
  }

  if (typeof musicState.volume === 'number' && !musicVolTimer) {
    const pct = Math.round(Math.min(1, Math.max(0, musicState.volume)) * 100);
    els.musicVolumeSlider.value = String(pct);
    els.musicVolumeVal.textContent = `${pct}%`;
  }
}

function resetMusicBar() {
  els.musicBar.hidden = true;
  els.btnMusic.setAttribute('aria-pressed', 'false');
  els.musicUrlInput.value = '';
  isMusicSeeking = false;
  isMusicSearching = false;
  musicSearchReqId += 1;
  clearMusicSearchResults();
  setMusicSearchStatus(null);
  renderMusicState({
    status: 'idle',
    status_message: null,
    title: null,
    artist: null,
    position_secs: 0,
    duration_secs: 0,
    buffered_secs: 0,
    buffering: false,
    needs_auth: false,
  });
}

function appendChatMessage(from, text, isSelf) {
  const bubble = document.createElement('div');
  bubble.className = isSelf ? 'chat-bubble self' : 'chat-bubble';
  const sender = document.createElement('strong');
  sender.textContent = isSelf ? `${from} (You)` : from;
  const body = document.createElement('span');
  body.textContent = text;
  bubble.append(sender, body);
  els.chatMessages.appendChild(bubble);
  els.chatMessages.scrollTop = els.chatMessages.scrollHeight;
}

function handleBackendEvent(ev) {
  switch (ev.type) {
    case 'connectionState':
      els.connectionDot.className = `status-dot ${ev.state}`;
      els.connectionText.textContent = ev.detail || ev.state;
      if (ev.state === 'disconnected') {
        for (const pid of [...remotePeers.keys()]) removePeerTile(pid);
        els.roomView.hidden = true;
        els.lobbyView.hidden = false;
        if (els.chatDrawer.matches(':popover-open')) els.chatDrawer.hidePopover();
        resetMusicBar();
      }
      break;
    case 'roomJoined':
      els.roomTitle.textContent = ev.room_id;
      els.connectionText.textContent = ev.is_presenter ? 'Connected (Host)' : 'Connected';
      announce(`Joined room ${ev.room_id}`);
      break;
    case 'peerJoined':
      ensurePeerTile(ev.peer_id, ev.peer_name);
      showToast(`${ev.peer_name} joined`);
      break;
    case 'peerLeft':
      removePeerTile(ev.peer_id);
      break;
    case 'peerConnectionState': {
      const peer = remotePeers.get(ev.peer_id);
      if (peer && ev.state === 'connected') {
        peer.hint.textContent = 'Audio connected';
      }
      break;
    }
    case 'peerStatus': {
      const peer = remotePeers.get(ev.peer_id);
      if (!peer) break;
      if (ev.element === 'audio') peer.mutePill.hidden = !!ev.status;
      if (ev.element === 'video' && !ev.status) {
        peer.img.hidden = true;
        peer.avatar.hidden = false;
        peer.hint.textContent = 'Camera off';
      }
      break;
    }
    case 'audioStatus': {
      const cap = ev.capture;
      const play = ev.playback;
      const isExcl = cap.mode === 'exclusive';
      const isRaw = !isExcl && cap.mode === 'shared' && !!cap.raw_mode;
      els.audioModeBadge.classList.toggle('exclusive', isExcl);
      els.audioModeBadge.classList.toggle('shared-raw', isRaw);
      const capBits = cap.valid_bits || cap.bits_per_sample || 32;
      els.audioModeBadge.textContent =
        `MIC: ${formatModeLabel(cap)} ${formatRateKhz(cap.sample_rate)} ${capBits}b ${cap.channels}ch (${cap.buffer_ms.toFixed(1)} ms)`;
      const playBits = play.valid_bits || play.bits_per_sample || 32;
      els.audioModeBadge.title =
        `Mic: ${cap.device_name || 'Default'} — ${formatModeLabel(cap)} ${cap.sample_rate} Hz ${capBits}-bit ${cap.channels}ch (${cap.buffer_ms.toFixed(1)} ms)\n` +
        `Speaker: ${play.device_name || 'Default'} — ${formatModeLabel(play)} ${play.sample_rate} Hz ${playBits}-bit ${play.channels}ch (${play.buffer_ms.toFixed(1)} ms)`;
      break;
    }
    case 'micLevel': {
      const pct = `${Math.round(Math.min(1, Math.max(0, ev.level)) * 100)}%`;
      els.micMeterFill.style.width = pct;
      if (els.settingsMicMeterFill) els.settingsMicMeterFill.style.width = pct;
      const peakDb = typeof ev.peak_db === 'number' ? ev.peak_db : -96;
      const rmsDb = typeof ev.rms_db === 'number' ? ev.rms_db : -96;
      const chTag = ev.active_channel > 0 ? ` Ch${ev.active_channel}` : '';
      const dbText = peakDb <= -80 ? `— dB${chTag}` : `${Math.round(peakDb)} dB${chTag}`;
      if (els.micDbBadge) {
        els.micDbBadge.textContent = ev.limiting ? `LIM ${Math.round(peakDb)} dB` : dbText;
        els.micDbBadge.classList.toggle('limiting', !!ev.limiting);
        els.micDbBadge.title = `Peak: ${peakDb.toFixed(1)} dBFS | RMS: ${rmsDb.toFixed(1)} dBFS`;
      }
      if (els.settingsMicDbVal) {
        els.settingsMicDbVal.textContent = ev.limiting ? `LIM ${Math.round(peakDb)} dB` : dbText;
      }
      break;
    }
    case 'localVideoFrame':
      if (settings.video_enabled) {
        els.localVideoImg.src = ev.data_url;
        els.localVideoImg.hidden = false;
        els.localAvatar.hidden = true;
      }
      break;
    case 'remoteVideoFrame': {
      const peer = ensurePeerTile(ev.peer_id, 'Student');
      peer.img.src = ev.data_url;
      peer.img.hidden = false;
      peer.avatar.hidden = true;
      break;
    }
    case 'latencyStats':
      els.jitterBadge.textContent = `Jitter buf: ${ev.jitter_buffered_ms}/${ev.jitter_target_ms} ms`;
      break;
    case 'chatMessage':
      appendChatMessage(ev.from, ev.text, ev.is_self);
      if (!els.chatDrawer.matches(':popover-open') && !ev.is_self) {
        showToast(`${ev.from}: ${ev.text}`);
      }
      break;
    case 'musicState':
      renderMusicState(ev);
      break;
    case 'musicSearchStatus':
      if (ev.message) {
        setMusicSearchStatus(ev.message);
      } else if (isMusicSearching) {
        setMusicSearchStatus('Searching YouTube...');
      }
      break;
    case 'youtubeAuthStatus':
      renderYoutubeAuthStatus(ev);
      if (ev.signed_in) {
        showToast('Signed in to YouTube');
      } else if (ev.has_cookies) {
        showToast('YouTube cookies saved');
      }
      break;
    case 'error':
      showToast(ev.message);
      if (!els.lobbyView.hidden) {
        els.lobbyError.textContent = ev.message;
        els.lobbyError.hidden = false;
      }
      break;
  }
}

// Toolbar roving-tabindex fallback when native `focusgroup` is unsupported
function installToolbarKeyboardFallback() {
  if ('focusGroup' in HTMLElement.prototype) return;
  const bar = els.callToolbar;
  const items = Array.from(bar.querySelectorAll('button'));
  items.forEach((b, i) => {
    b.tabIndex = i === 0 ? 0 : -1;
  });
  bar.addEventListener('focusin', ({ target }) => {
    if (items.includes(target)) {
      items.forEach((b) => {
        b.tabIndex = b === target ? 0 : -1;
      });
    }
  });
  bar.addEventListener('keydown', (e) => {
    const idx = items.indexOf(document.activeElement);
    if (idx === -1) return;
    let next = -1;
    if (e.key === 'ArrowRight') next = (idx + 1) % items.length;
    else if (e.key === 'ArrowLeft') next = (idx - 1 + items.length) % items.length;
    else if (e.key === 'Home') next = 0;
    else if (e.key === 'End') next = items.length - 1;
    if (next !== -1) {
      e.preventDefault();
      items[next].focus();
    }
  });
}

// Fallback for light-dismiss (`closedby="any"`) when unsupported
function installDialogLightDismissFallback() {
  if ('closedBy' in HTMLDialogElement.prototype) return;
  const dialog = els.settingsDialog;
  let pressedOutside = false;
  const outside = (e) => {
    const r = dialog.getBoundingClientRect();
    return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
  };
  dialog.addEventListener('pointerdown', (e) => {
    pressedOutside = outside(e);
  });
  dialog.addEventListener('pointerup', (e) => {
    if (pressedOutside && outside(e)) dialog.close();
  });
}

// Event Listeners
els.joinForm.addEventListener('submit', async (e) => {
  e.preventDefault();
  els.lobbyError.hidden = true;
  settings = {
    ...settings,
    server_url: els.serverUrlInput.value.trim(),
    room_id: els.roomInput.value.trim(),
    peer_name: els.nameInput.value.trim() || 'Teacher',
    wasapi_exclusive: els.lobbyExclusiveToggle.checked,
  };
  els.localNameBadge.textContent = `${settings.peer_name} (You)`;
  els.localInitials.textContent = initialsOf(settings.peer_name);
  els.roomTitle.textContent = settings.room_id;

  try {
    els.lobbyView.hidden = true;
    els.roomView.hidden = false;
    await invoke('join_room', { settings });
  } catch (err) {
    els.roomView.hidden = true;
    els.lobbyView.hidden = false;
    els.lobbyError.textContent = String(err);
    els.lobbyError.hidden = false;
  }
});

els.btnMic.addEventListener('click', async () => {
  const next = !settings.audio_enabled;
  settings.audio_enabled = next;
  els.btnMic.setAttribute('aria-pressed', String(next));
  els.localMuteBadge.hidden = next;
  announce(next ? 'Microphone unmuted' : 'Microphone muted');
  try {
    await invoke('set_audio_enabled', { enabled: next });
  } catch (err) {
    showToast(`Mic toggle failed: ${err}`);
  }
});

els.btnCam.addEventListener('click', async () => {
  const next = !settings.video_enabled;
  settings.video_enabled = next;
  els.btnCam.setAttribute('aria-pressed', String(next));
  if (!next) {
    els.localVideoImg.hidden = true;
    els.localAvatar.hidden = false;
  }
  announce(next ? 'Camera on' : 'Camera off');
  try {
    await invoke('set_video_enabled', { enabled: next });
  } catch (err) {
    showToast(`Camera toggle failed: ${err}`);
  }
});

els.btnCopyLink.addEventListener('click', async () => {
  const base = settings.server_url.replace(/\/+$/, '');
  const inviteUrl = `${base}/join/${encodeURIComponent(settings.room_id)}`;
  try {
    await navigator.clipboard.writeText(inviteUrl);
    showToast('Student invite link copied');
    announce('Student invite link copied');
  } catch {
    showToast(inviteUrl);
    announce('Copy failed');
  }
});

els.btnMusic.addEventListener('click', () => {
  const show = els.musicBar.hidden;
  els.musicBar.hidden = !show;
  els.btnMusic.setAttribute('aria-pressed', String(show));
  if (show && !musicState.title) {
    els.musicUrlInput.focus();
  }
});

els.btnMusicCloseBar.addEventListener('click', () => {
  els.musicBar.hidden = true;
  els.btnMusic.setAttribute('aria-pressed', 'false');
});

els.musicUrlInput.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && !els.musicSearchResults.hidden) {
    e.preventDefault();
    clearMusicSearchResults();
    setMusicSearchStatus(null);
  }
});

els.musicLoadForm.addEventListener('submit', async (e) => {
  e.preventDefault();
  const value = els.musicUrlInput.value.trim();
  if (!value) return;

  if (isYouTubeUrl(value)) {
    musicSearchReqId += 1;
    clearMusicSearchResults();
    setMusicSearchStatus(null);
    try {
      await invoke('music_load', { url: value });
    } catch (err) {
      renderMusicState({ status: 'error', status_message: String(err) });
    }
    return;
  }

  const reqId = ++musicSearchReqId;
  isMusicSearching = true;
  els.btnMusicLoad.disabled = true;
  clearMusicSearchResults();
  setMusicSearchStatus('Searching YouTube...');
  try {
    const results = await invoke('music_search', { query: value });
    if (reqId !== musicSearchReqId) return;
    renderMusicSearchResults(results);
  } catch (err) {
    if (reqId !== musicSearchReqId) return;
    clearMusicSearchResults();
    setMusicSearchStatus(String(err), true);
  } finally {
    if (reqId === musicSearchReqId) {
      isMusicSearching = false;
      els.btnMusicLoad.disabled = musicState.status === 'loading';
    }
  }
});

els.btnMusicPlayPause.addEventListener('click', async () => {
  try {
    await invoke('music_set_playing', { playing: musicState.status !== 'playing' });
  } catch (err) {
    showToast(`Music toggle failed: ${err}`);
  }
});

els.btnMusicBack5.addEventListener('click', async () => {
  const target = Math.max(0, (Number(musicState.position_secs) || 0) - 5);
  try {
    await invoke('music_seek', { positionSecs: target });
  } catch (err) {
    showToast(`Seek failed: ${err}`);
  }
});

els.musicSeekSlider.addEventListener('pointerdown', () => {
  isMusicSeeking = true;
});
els.musicSeekSlider.addEventListener('input', () => {
  isMusicSeeking = true;
  els.musicTimeCurrent.textContent = formatTrackTime(els.musicSeekSlider.value);
});
const commitMusicSeek = async () => {
  if (!isMusicSeeking) return;
  const pos = Number(els.musicSeekSlider.value) || 0;
  isMusicSeeking = false;
  try {
    await invoke('music_seek', { positionSecs: pos });
  } catch (err) {
    showToast(`Seek failed: ${err}`);
  }
};
els.musicSeekSlider.addEventListener('change', commitMusicSeek);
els.musicSeekSlider.addEventListener('pointerup', commitMusicSeek);

els.musicVolumeSlider.addEventListener('input', () => {
  const pct = Number(els.musicVolumeSlider.value);
  els.musicVolumeVal.textContent = `${pct}%`;
  const vol = pct / 100;
  settings.music_volume = vol;
  clearTimeout(musicVolTimer);
  musicVolTimer = setTimeout(async () => {
    musicVolTimer = null;
    try {
      await invoke('music_set_volume', { volume: vol });
    } catch (err) {
      showToast(`Music volume failed: ${err}`);
    }
  }, 60);
});

els.btnYoutubeSignIn.addEventListener('click', async () => {
  try {
    await invoke('open_youtube_signin');
    els.musicStatus.textContent =
      'Sign in to YouTube in the new window, then close it — your track will resume automatically.';
    els.musicStatus.classList.remove('is-error');
    els.musicStatusRow.hidden = false;
  } catch (err) {
    showToast(`Could not open YouTube sign-in: ${err}`);
  }
});

els.btnMusicStop.addEventListener('click', async () => {
  els.musicUrlInput.value = '';
  try {
    await invoke('music_stop');
  } catch (err) {
    showToast(`Music stop failed: ${err}`);
  }
});

els.btnChat.addEventListener('click', () => {
  if (els.chatDrawer.matches(':popover-open')) {
    els.chatDrawer.hidePopover();
  } else {
    els.chatDrawer.showPopover();
    els.chatInput.focus();
  }
});

els.chatDrawer.addEventListener('toggle', ({ newState }) => {
  els.btnChat.setAttribute('aria-pressed', String(newState === 'open'));
});

els.closeChatBtn.addEventListener('click', () => {
  els.chatDrawer.hidePopover();
});

els.chatForm.addEventListener('submit', async (e) => {
  e.preventDefault();
  const text = els.chatInput.value.trim();
  if (!text) return;
  els.chatInput.value = '';
  try {
    await invoke('send_chat', { text });
  } catch (err) {
    showToast(`Chat failed: ${err}`);
  }
});

async function openSettings() {
  await Promise.all([refreshDevices(), refreshYoutubeAuthStatus()]);
  hydrateForms();
  els.settingsDialog.showModal();
}

els.btnSettingsYtSignIn.addEventListener('click', async () => {
  try {
    await invoke('open_youtube_signin');
    showToast('Sign in to YouTube, then close the popup window');
  } catch (err) {
    showToast(`Could not open YouTube sign-in: ${err}`);
  }
});

els.btnSettingsYtSignOut.addEventListener('click', async () => {
  try {
    const status = await invoke('logout_youtube');
    renderYoutubeAuthStatus(status);
    showToast('Cleared saved YouTube sign-in');
  } catch (err) {
    showToast(`Failed to clear YouTube cookies: ${err}`);
  }
});

els.btnSettings.addEventListener('click', openSettings);
els.lobbySettingsBtn.addEventListener('click', openSettings);
els.refreshDevicesBtn.addEventListener('click', refreshDevices);

els.micGainSlider.addEventListener('input', () => {
  els.micGainVal.textContent = formatGainDb(els.micGainSlider.value);
});
els.volumeSlider.addEventListener('input', () => {
  els.volumeVal.textContent = `${els.volumeSlider.value}%`;
});
els.jitterSlider.addEventListener('input', () => {
  els.jitterVal.textContent = `${els.jitterSlider.value} ms`;
});

els.settingsForm.addEventListener('submit', async (e) => {
  e.preventDefault();
  settings = {
    ...settings,
    mic_device_id: els.micSelect.value || null,
    input_channel_mode: els.inputChannelSelect.value || 'auto',
    mic_gain_db: Number(els.micGainSlider.value),
    speaker_device_id: els.speakerSelect.value || null,
    camera_device_id: els.cameraSelect.value || null,
    wasapi_exclusive: els.exclusiveToggle.checked,
    output_volume: Number(els.volumeSlider.value) / 100,
    jitter_buffer_ms: Number(els.jitterSlider.value),
  };
  els.lobbyExclusiveToggle.checked = settings.wasapi_exclusive;
  try {
    settings = await invoke('update_settings', { settings });
    showToast('Settings applied');
    els.settingsDialog.close();
  } catch (err) {
    showToast(`Failed to save settings: ${err}`);
  }
});

els.btnLeave.addEventListener('click', async () => {
  await invoke('leave_room');
});

async function init() {
  installToolbarKeyboardFallback();
  installDialogLightDismissFallback();
  if (tauriEvent) {
    await tauriEvent.listen('mirotalk:event', (event) => handleBackendEvent(event.payload));
  }
  try {
    settings = await invoke('get_settings');
    hydrateForms();
  } catch {
    hydrateForms();
  }
  refreshYoutubeAuthStatus();
}

init();
