const token = '__TOKEN__';
const $ = selector => document.querySelector(selector);
const settings = $('#settings'), nearby = $('#nearbyPanel'), plot = $('#plot');
const portrait = matchMedia('(max-width: 680px) and (max-aspect-ratio: 4/5)');
let busy = '', sending = false, finished = false, failed = false, poll, timer, retryDelay = 1800;
let local, current = [], selected, shown = [], lastRender = '', locatedId;

function note(text, error = false, el = nearby.open ? $('#listStatus') : $('#status')) {
  // A dialog may have opened or closed while waiting for the other machine.
  if (el === $('#status')) $('#listStatus').textContent = '';
  if (el === $('#listStatus')) $('#status').textContent = '';
  el.className = `status ${error ? 'error' : 'ok'}`;
  el.textContent = text;
}

async function api(path, args = '', method = 'POST', signal) {
  const response = await fetch(`${path}?token=${token}${args}`, {method, signal, cache:'no-store'});
  const data = await response.json();
  if (!response.ok || data.ok === false) throw Error(data.message || '请求失败，请稍后重试');
  return data;
}

function finish(message) {
  finished = true;
  clearTimeout(timer);
  $('dialog[open]')?.close();
  const section = document.createElement('section');
  section.setAttribute('role', 'status');
  section.textContent = message;
  $('main').replaceChildren($('.brand'), section);
  $('main').className = 'finished';
  document.querySelectorAll('dialog').forEach(dialog => dialog.remove());
}

for (const button of document.querySelectorAll('[data-dialog]')) {
  button.setAttribute('aria-haspopup', 'dialog');
  button.setAttribute('aria-controls', button.dataset.dialog);
  button.onclick = () => document.getElementById(button.dataset.dialog).showModal();
}
for (const dialog of document.querySelectorAll('dialog')) {
  dialog.querySelector('.dismiss').onclick = () => dialog.close();
  dialog.onclick = event => {
    if (event.target !== dialog) return;
    const rect = dialog.getBoundingClientRect();
    if (event.clientX < rect.left || event.clientX > rect.right || event.clientY < rect.top || event.clientY > rect.bottom) dialog.close();
  };
}

function findByIP() {
  nearby.showModal();
  $('#manual').open = true;
  $('#address').focus();
}

function select(device) {
  if (busy || sending || failed) return;
  selected = device;
  nearby.close();
  note('');
  renderDevices();
}

function activateNode(event) {
  const node = event.target.closest('[data-slot]');
  if (!node || event.repeat) return;
  if (event.type === 'keydown' && !['Enter', ' '].includes(event.key)) return;
  event.preventDefault();
  const slot = node.dataset.slot;
  if (slot === 'local') return $(settings ? '#settingsPanel' : '#filesPanel').showModal();
  if (slot === 'find') return findByIP();
  if (slot === 'link' || shown[slot]?.id === selected?.id) return nearby.showModal();
  if (shown[slot]) select(shown[slot]);
}
plot.addEventListener('click', activateNode);
plot.addEventListener('keydown', activateNode);
portrait.addEventListener('change', () => { if (!finished) renderDevices(); });

function linkState(device) {
  if (failed) return '状态未知';
  if (!device.online) return device.paired ? '已配对 · 离线' : '离线';
  if (device.connected) return device.sync ? '已配对 · 在线' : '已配对 · 对方未开启同步';
  return device.paired ? '对方未配对' : '在线';
}

function act(device, kind) {
  if (busy || sending || failed) return;
  selected = device;
  if (kind === 'send') nearby.close();
  run(kind, async () => {
    note(kind === 'send' ? `正在发送到 ${device.name}，请留意对方的接收确认…`
      : kind === 'connect' ? `请在 ${device.name} 上确认配对…` : '正在断开…');
    const paths = {send:'/api/send', connect:'/api/connect', disconnect:'/api/disconnect'};
    const result = await api(paths[kind], `&id=${encodeURIComponent(device.id)}`);
    if (kind === 'disconnect' && !device.online) selected = null;
    note(result.message);
  });
}

function renderList() {
  const list = $('#devices');
  const focused = document.activeElement.dataset.key;
  list.replaceChildren();
  const online = current.filter(d => d.online).length;
  $('#showNearby span').textContent = current.length > 3 ? `附近设备 (${current.length})` : '附近设备';
  $('#count').textContent = failed ? '服务连接中断' : `${online} 台在线`;
  $('#empty').hidden = current.length > 0 || failed;
  for (const device of current) {
    const row = document.createElement('div');
    row.className = 'device';
    row.innerHTML = '<button class="choose" type="button"><span class="avatar" aria-hidden="true"></span><span class="meta"><strong></strong><code></code><small></small></span></button><div class="actions"></div>';
    const choose = row.querySelector('.choose');
    choose.dataset.key = device.id;
    choose.setAttribute('aria-label', `选择：${device.name}`);
    choose.setAttribute('aria-pressed', String(device.id === selected?.id));
    choose.disabled = !!busy || sending || failed;
    choose.onclick = () => select(device);
    row.querySelector('.avatar').textContent = device.emoji;
    row.querySelector('strong').textContent = device.name;
    row.querySelector('code').textContent = device.addr;
    const state = row.querySelector('small');
    state.textContent = linkState(device);
    if (device.online && !failed) state.className = 'ok';
    function action(label, kind, primary, disabled = false) {
      const button = document.createElement('button');
      button.textContent = label;
      button.type = 'button';
      button.dataset.key = `${device.id}-${kind}`;
      button.setAttribute('aria-label', `${label}：${device.name}`);
      button.disabled = disabled || !!busy || sending || failed;
      if (primary) button.className = 'primary';
      button.onclick = () => act(device, kind);
      row.querySelector('.actions').append(button);
    }
    if (!settings) action('发送', 'send', device.online, !device.online);
    else {
      if (!device.connected && device.online) action(device.paired ? '重新配对' : '配对', 'connect', true);
      if (device.paired) action(device.online ? '断开' : '移除配对', 'disconnect', false);
    }
    list.append(row);
  }
  if (focused) [...list.querySelectorAll('button')].find(b => b.dataset.key === focused)?.focus({preventScroll:true});
}

function syncSummary() {
  if (failed) return '无法检查本机服务';
  if (!local.online) return '请检查托盘服务和传输端口';
  if (!selected) return '请在同一局域网的电脑上打开 ClipIt';
  if (selected.online && !selected.paired) return '对方在线 · 未配对';
  if (!selected.connected || !selected.sync) return linkState(selected);
  return settings.elements.clipboard.defaultChecked ? '已配对 · 双方已开启自动发送' : '已配对 · 本机未开启自动发送';
}

function renderDock() {
  const online = selected?.online && !failed;
  const sendingNow = busy === 'send' || sending;
  // Manual sends require the peer's receiver, not our own receiver or a pairing.
  const ready = !failed && (settings ? local.online : online);
  let service;
  if (failed) service = '连接中断';
  else if (settings) service = ready ? '本机可接收' : '本机服务未就绪';
  else if (sendingNow) service = '发送中';
  else service = online ? '对方在线' : selected ? '对方离线' : '正在查找…';
  $('#service').className = ready ? 'ok' : '';
  $('#service span').textContent = service;
  if (settings) {
    const address = local.addr || (local.port ? `TCP ${local.port}` : '地址未知');
    $('#service code').textContent = address;
    $('#localDetails').textContent = `${service} · ${address}`;
    $('#linkState').textContent = syncSummary();
  }
  $('#direction').textContent = !selected ? '未发现设备' : !online ? (failed ? '状态未知' : '对方离线')
    : settings ? '已选设备' : '发送至';
  $('#recipient span').textContent = selected?.name || '附近设备';
  $('#recipient').title = selected ? `${selected.name} · ${selected.addr}` : '选择设备';
  const action = $('#action');
  let label, click;
  if (failed) {
    label = '重新检查'; click = () => { retryDelay = 1800; refresh(); };
  } else if (!selected) {
    label = '按 IP 查找'; click = findByIP;
  } else if (settings && online && !selected.connected) {
    label = selected.paired ? '重新配对' : '配对设备'; click = () => act(selected, 'connect');
  } else if (!settings && online) {
    label = sendingNow ? '发送中…' : '发送文件'; click = () => act(selected, 'send');
  } else {
    label = settings && selected.paired ? '管理配对' : '切换设备'; click = () => nearby.showModal();
  }
  action.querySelector('span').textContent = label;
  $('#upload').toggleAttribute('hidden', !!settings || !online);
  action.disabled = !!busy || (sending && !failed);
  action.onclick = click;
  for (const button of document.querySelectorAll('#lookup button, #save, #close')) {
    button.disabled = !!busy || sending || failed;
  }
}

function renderDevices() {
  if (!local) return;
  const key = JSON.stringify([local, current, selected, busy, sending, failed, portrait.matches]);
  if (key === lastRender) return;
  lastRender = key;
  renderDock();
  renderList();

  // Keep the selected UUID in view even when the LAN has more than three peers.
  // On a narrow screen show one leg at a time; the list still contains every peer.
  const focus = document.activeElement.dataset.slot;
  const focusId = shown[focus]?.id;
  const limit = portrait.matches ? 1 : 3;
  shown = current.slice(0, limit);
  if (selected && !shown.some(d => d.id === selected.id)) {
    if (shown.length === limit) shown.pop();
    shown.push(selected);
  }
  const index = shown.findIndex(d => d.id === selected?.id);
  const live = !failed && local.online && !!selected?.online;
  const state = failed ? '连接中断' : !local.online ? '本机未就绪' : !selected ? '等待设备'
    : !live ? '对方离线' : busy === 'send' ? '正在发送' : '局域网直连';
  drawTopology(plot, {
    local: failed ? {...local, online:false} : local,
    peers: failed ? shown.map(d => ({...d, online:false})) : shown,
    selected:index, settings:!!settings, live, failed, state,
    sending:busy === 'send', portrait:portrait.matches,
  });
  if (focus !== undefined) {
    const next = focusId ? shown.findIndex(d => d.id === focusId) : focus;
    plot.querySelector(`[data-slot="${next}"]`)?.focus({preventScroll:true});
  }
}

async function refresh() {
  if (finished || poll || busy) return;
  const request = poll = new AbortController();
  // A stalled local panel must not leave a stale green route indefinitely.
  const timeout = setTimeout(() => request.abort(), 6000);
  try {
    const data = await api(settings ? '/api/devices' : '/api/state', '', 'GET', request.signal);
    if (poll !== request) return;
    if (failed) note('已重新连接');
    failed = false;
    retryDelay = 1800;
    local = {name:data.localName, platform:data.platform, addr:data.localAddr, port:data.port, online:!settings || data.ready};
    current = settings ? data.devices : data.peers;
    if (!settings) {
      sending = data.sending;
      if (data.phone) $('#downloads').textContent = `已下载 ${data.phone.downloads} 次`;
    }
    // Never redirect a pending send to a different machine when discovery reorders
    // or evicts peers. A vanished target stays offline until the user switches.
    const found = locatedId && current.find(d => d.id === locatedId);
    locatedId = null;
    const previous = selected && current.find(d => d.id === selected.id);
    selected = found || previous || (selected ? {...selected, online:false, paired:false, connected:false} : current[0]);
  } catch {
    if (poll !== request) return;
    failed = true;
    retryDelay = Math.min(retryDelay * 2, 15000);
    local ??= {name:'本机', online:false};
    note('无法连接本地页面服务，请重新打开此面板。', true);
  } finally {
    clearTimeout(timeout);
    if (poll === request) {
      poll = null;
      renderDevices();
      scheduleRefresh();
    }
  }
}

function scheduleRefresh() {
  if (finished) return;
  clearTimeout(timer);
  timer = setTimeout(() => {
    if (document.hidden) scheduleRefresh();
    else refresh();
  }, failed ? retryDelay : 1800);
}

async function run(kind, task, target) {
  if (busy || finished || sending || failed) return;
  poll?.abort();
  poll = null;
  busy = kind;
  renderDevices();
  try { await task(); }
  catch (err) { note(err.message, true, target); }
  finally {
    busy = '';
    if (!finished) await refresh();
  }
}

$('#lookup').onsubmit = event => {
  event.preventDefault();
  run('lookup', async () => {
    const address = $('#address').value.trim();
    if (!/^[0-9.]+(:[0-9]+)?$/.test(address)) throw Error('请输入 IPv4 地址，可附带端口');
    note('正在检查对方的文件服务…');
    const result = await api('/api/locate', `&addr=${address}`);
    locatedId = result.id;
    $('#manual').open = false;
    note(result.message);
  });
};

if (settings) {
  for (const icon of ['💻','🖥️','🍎','📁','🏠','🚀','📋']) {
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = icon;
    button.setAttribute('aria-label', `使用图标 ${icon}`);
    button.onclick = () => { $('#emoji').value = icon; $('#emoji').focus(); };
    $('.presets').append(button);
  }
  $('#policy').onchange = () => {
    const hints = {
      'confirm':'首次接收时可选择始终允许该设备。',
      'trusted-only':'配对不等于信任。请先在接收确认页选择始终允许。',
      'accept-all':'局域网内的任何设备都可以向你发送文件。'
    };
    $('#policyHint').textContent = hints[$('#policy').value];
    $('#policyHint').className = $('#policy').value === 'accept-all' ? 'error' : '';
  };
  $('#policy').onchange();
  $('#feedback').onchange = () => {
    const hints = {
      'subtle':'捕获复制、同步进行中、完成或失败时，仅在托盘图标和菜单中轻柔提示，不弹窗不发声。',
      'notify':'除托盘微提示外，在同步完成或失败时显示短暂自动消失的静音桌面通知。',
      'off':'关闭所有托盘动画、状态角标和桌面通知，保持完全静默。'
    };
    $('#feedbackHint').textContent = hints[$('#feedback').value];
  };
  $('#feedback').onchange();
  const port = $('#port'), sync = settings.elements.clipboard;
  settings.oninput = () => {
    $('#restartHint').hidden = port.value === port.defaultValue && sync.checked === sync.defaultChecked;
  };
  settings.onsubmit = event => {
    event.preventDefault();
    run('save', async () => {
      const result = await api('/save', '&' + new URLSearchParams(new FormData(settings)));
      finish(result.message);
    }, $('#saved'));
  };
} else {
  $('#close').onclick = () => run('close', async () => {
    await api('/api/close');
    finish('分享已结束，下载链接已失效。可以关闭本页。');
  });
  if ($('#copy')) $('#copy').onclick = async () => {
    try {
      await navigator.clipboard.writeText($('#url').textContent);
      $('#copy').textContent = '链接已复制';
    } catch {
      $('.phone details').open = true;
      $('#copy').textContent = '请手动复制下方链接';
    }
  };
}
refresh();
document.addEventListener('visibilitychange', () => {
  if (!document.hidden) {
    retryDelay = 1800;
    refresh();
  }
});
window.addEventListener('online', () => {
  retryDelay = 1800;
  refresh();
});
