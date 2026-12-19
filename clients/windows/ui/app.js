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
  btnChat: document.getElementById('btnChat'),
  btnSettings: document.getElementById('btnSettings'),
  btnLeave: document.getElementById('btnLeave'),
  chatDrawer: document.getElementById('chatDrawer'),
  closeChatBtn: document.getElementById('closeChatBtn'),
  chatMessages: document.getElementById('chatMessages'),
  chatForm: document.getElementById('chatForm'),
  chatInput: document.getElementById('chatInput'),
  settingsDialog: document.getElementById('settingsDialog'),
  settingsForm: document.getElementById('settingsForm'),
  micSelect: document.getElementById('micSelect'),
  speakerSelect: document.getElementById('speakerSelect'),
  cameraSelect: document.getElementById('cameraSelect'),
  exclusiveToggle: document.getElementById('exclusiveToggle'),
  volumeSlider: document.getElementById('volumeSlider'),
  volumeVal: document.getElementById('volumeVal'),
  jitterSlider: document.getElementById('jitterSlider'),
  jitterVal: document.getElementById('jitterVal'),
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
  jitter_buffer_ms: 10,
  audio_enabled: true,
  video_enabled: true,
  output_volume: 1.0,
};

const remotePeers = new Map();
let toastTimer = null;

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

function hydrateForms() {
  els.serverUrlInput.value = settings.server_url;
  els.roomInput.value = settings.room_id;
  els.nameInput.value = settings.peer_name;
  els.lobbyExclusiveToggle.checked = !!settings.wasapi_exclusive;
  els.exclusiveToggle.checked = !!settings.wasapi_exclusive;
  const volPct = Math.round((settings.output_volume ?? 1.0) * 100);
  els.volumeSlider.value = String(volPct);
  els.volumeVal.textContent = `${volPct}%`;
  els.jitterSlider.value = String(settings.jitter_buffer_ms ?? 10);
  els.jitterVal.textContent = `${settings.jitter_buffer_ms ?? 10} ms`;
  els.btnMic.setAttribute('aria-pressed', String(!!settings.audio_enabled));
  els.btnCam.setAttribute('aria-pressed', String(!!settings.video_enabled));
  els.localMuteBadge.hidden = !!settings.audio_enabled;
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
      const isExcl = cap.mode === 'exclusive' || play.mode === 'exclusive';
      els.audioModeBadge.classList.toggle('exclusive', isExcl);
      els.audioModeBadge.textContent = `WASAPI: ${play.mode.toUpperCase()} (${play.buffer_ms.toFixed(1)} ms)`;
      break;
    }
    case 'micLevel':
      els.micMeterFill.style.width = `${Math.round(Math.min(1, Math.max(0, ev.level)) * 100)}%`;
      break;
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
  await refreshDevices();
  hydrateForms();
  els.settingsDialog.showModal();
}

els.btnSettings.addEventListener('click', openSettings);
els.lobbySettingsBtn.addEventListener('click', openSettings);
els.refreshDevicesBtn.addEventListener('click', refreshDevices);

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
    speaker_device_id: els.speakerSelect.value || null,
    camera_device_id: els.cameraSelect.value || null,
    wasapi_exclusive: els.exclusiveToggle.checked,
    output_volume: Number(els.volumeSlider.value) / 100,
    jitter_buffer_ms: Number(els.jitterSlider.value),
  };
  els.lobbyExclusiveToggle.checked = settings.wasapi_exclusive;
  try {
    settings = await invoke('update_settings', { settings });
    showToast('Settings saved');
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
}

init();
