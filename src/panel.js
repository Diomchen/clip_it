'use strict';
const token = '__TOKEN__';
const $ = selector => document.querySelector(selector);
const settings = $('#settings');
let busy = false, finished = false, refreshing = false, failed = false;
let current = [], sending = false, lastRender = '';

function note(text, error = false, el = $('#status')) {
  el.className = `status ${error ? 'error' : 'ok'}`;
  el.textContent = text;
}

async function api(path, args = '', method = 'POST') {
  const response = await fetch(`${path}?token=${token}${args}`, {method, cache:'no-store'});
  const data = await response.json();
  if (!response.ok || data.ok === false) throw Error(data.message || '请求失败，请稍后重试');
  return data;
}

function finish(message) {
  finished = true;
  const section = document.createElement('section');
  section.setAttribute('role', 'status');
  section.textContent = message;
  $('.columns').replaceWith(section);
  $('#service')?.remove();
  $('#close')?.remove();
  $('footer').remove();
}

function renderDevices() {
  const key = JSON.stringify([current, busy, sending, failed]);
  if (key === lastRender) return;
  lastRender = key;
  const list = $('#devices');
  const focused = document.activeElement.dataset.key;
  list.replaceChildren();
  $('#count').textContent = failed ? '服务连接中断' : `${current.filter(d => d.online).length} 台在线`;
  $('#empty').hidden = current.length > 0 || failed;
  for (const device of current) {
    const row = document.createElement('div');
    row.className = 'device';
    row.innerHTML = '<span class="avatar" aria-hidden="true"></span><div class="meta"><strong></strong><code></code><small></small></div><div class="actions"></div>';
    row.querySelector('.avatar').textContent = device.emoji;
    row.querySelector('strong').textContent = device.name;
    row.querySelector('code').textContent = device.addr;
    const state = row.querySelector('small');
    state.textContent = !device.online ? (device.paired ? '已配对 · 离线' : '离线')
      : device.connected ? (device.sync ? '已配对 · 在线' : '已配对 · 对方未开启同步')
      : device.paired ? '对方未配对' : '在线';
    if (device.online) state.className = 'ok';
    function action(label, kind, primary, disabled = false) {
      const button = document.createElement('button');
      button.textContent = label;
      button.type = 'button';
      button.dataset.key = `${device.id}-${kind}`;
      button.setAttribute('aria-label', `${label}：${device.name}`);
      button.disabled = disabled || busy || sending || failed;
      if (primary) button.className = 'primary';
      button.onclick = () => run(async () => {
        const message = kind === 'send' ? `正在发送到 ${device.name}，请留意对方的接收确认…`
          : kind === 'connect' ? `请在 ${device.name} 上确认配对…` : '正在断开…';
        note(message);
        const path = kind === 'send' ? '/api/send' : `/api/${kind}`;
        const result = await api(path, `&id=${device.id}`);
        note(result.message);
      });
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

async function refresh() {
  if (finished || refreshing || busy) return;
  refreshing = true;
  try {
    const data = await api(settings ? '/api/devices' : '/api/state', '', 'GET');
    if (finished || busy) return;
    if (failed) note('已重新连接');
    failed = false;
    if (settings) {
      $('#service').className = data.ready ? 'ok' : '';
      $('#service span').textContent = data.ready ? '本机可接收' : '本机服务未就绪 · 请检查托盘和端口';
      $('#service code').textContent = data.localAddr || `TCP ${data.port}`;
      current = data.devices;
    } else {
      current = data.peers;
      sending = data.sending;
      $('#close').disabled = sending;
      if (data.phone) $('#downloads').textContent = `已下载 ${data.phone.downloads} 次`;
    }
  } catch {
    if (finished || busy) return;
    failed = true;
    if (settings) {
      $('#service').className = '';
      $('#service span').textContent = '无法检查本机服务';
    }
    note('无法连接本地页面服务，请重新打开此面板。', true);
  } finally {
    refreshing = false;
    if (!finished) renderDevices();
  }
}

async function run(task, target) {
  if (busy || finished) return;
  busy = true;
  const controls = document.querySelectorAll('#lookup button, #save, #close');
  controls.forEach(b => b.disabled = true);
  renderDevices();
  try { await task(); }
  catch (err) { note(err.message, true, target); }
  finally {
    busy = false;
    if (!finished) {
      controls.forEach(b => b.disabled = false);
      renderDevices();
      await refresh();
    }
  }
}

$('#lookup').onsubmit = event => {
  event.preventDefault();
  run(async () => {
    const address = $('#address').value.trim();
    if (!/^[0-9.]+(:[0-9]+)?$/.test(address)) throw Error('请输入 IPv4 地址，可附带端口');
    note('正在检查对方的文件服务…');
    const result = await api('/api/locate', `&addr=${address}`);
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
  const port = $('#port'), sync = settings.elements.clipboard;
  settings.oninput = () => {
    $('#restartHint').hidden = port.value === port.defaultValue && sync.checked === sync.defaultChecked;
  };
  settings.onsubmit = event => {
    event.preventDefault();
    run(async () => {
      const result = await api('/save', '&' + new URLSearchParams(new FormData(settings)));
      finish(result.message);
    }, $('#saved'));
  };
} else {
  $('#close').onclick = () => run(async () => {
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
setInterval(() => { if (!document.hidden) refresh(); }, 1800);
document.addEventListener('visibilitychange', () => { if (!document.hidden) refresh(); });
