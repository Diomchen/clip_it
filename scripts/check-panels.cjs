// Browser smoke test against two real ClipIt processes, no real LAN, clipboard or login changes.
// Requires playwright-core and a local Chrome install. Run after `cargo build --locked`.
const { chromium } = require('playwright-core');
const { spawn } = require('node:child_process');
const assert = require('node:assert/strict');
const { once } = require('node:events');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { createInterface } = require('node:readline');
const { setTimeout: wait } = require('node:timers/promises');
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'clipit-panels-'));
const binary = path.resolve('target/debug/clip-it');
const processes = [];
const errors = [];

async function availablePort() {
  const socket = net.createServer().listen(0, '127.0.0.1');
  await once(socket, 'listening');
  const port = socket.address().port;
  socket.close();
  return [42489,42491].includes(port) ? availablePort() : port;
}

function start(device, ...args) {
  const child = spawn(binary, args, {env:{ ...process.env,
    CLIP_IT_CONFIG_DIR: path.join(root,device), CLIP_IT_DOWNLOAD_DIR:path.join(root,device,'incoming'),
    CLIP_IT_LOOPBACK_ONLY:'1', CLIP_IT_NO_BROWSER:'1',
  }, stdio:['ignore','pipe','inherit']});
  processes.push(child);
  const lines = createInterface({input:child.stdout})[Symbol.asyncIterator]();
  child.nextLine = async match => {
    for (;;) {
      const {value,done} = await lines.next();
      assert(!done, 'panel process exited unexpectedly');
      if (match(value)) return value;
    }
  };
  child.nextUrl = () => child.nextLine(value => value.startsWith('http://127.0.0.1:'));
  return child;
}

async function checkLayout(page, name) {
  for (const width of [1180,375]) {
    await page.setViewportSize({width,height:width < 500 ? 1420 : 940});
    assert.equal(await page.locator('header').count(), 1);
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), `${name} overflows at ${width}`);
    if (process.env.CLIP_IT_SCREENSHOTS) await page.screenshot({path:path.join(process.env.CLIP_IT_SCREENSHOTS,`${name}-${width}.png`),fullPage:false});
  }
  await page.setViewportSize({width:1180,height:850});
}

async function main() {
  const browser = await chromium.launch({channel:'chrome', headless:true});
  try {
    const context = await browser.newContext();
    context.setDefaultTimeout(8000);
    context.on('page', page => page.on('pageerror', err => errors.push(err.message)));
    const [panel, confirmation, phone] = await Promise.all([context.newPage(),context.newPage(),context.newPage()]);
    const ports = {};
    for (const device of ['Mac','PC']) {
      const folder = path.join(root,device);
      fs.mkdirSync(folder);
      ports[device] = await availablePort();
      fs.writeFileSync(path.join(folder,'settings.json'), JSON.stringify({device_name:device,transfer_port:ports[device],clipboard_sync:false}));
    }
    let receiver = start('PC','serve');
    let sender = start('Mac','serve');
    const settings = start('Mac','configure');
    const url = await settings.nextUrl();
    const address = `127.0.0.1:${ports.PC}`;
    assert.equal((await fetch(new URL('/api/devices?token=bad', url))).status,403);
    await panel.goto(url);
    await panel.getByText('本机可接收').waitFor();
    await checkLayout(panel,'settings');
    await panel.locator('#manual summary').click();
    await panel.locator('#address').fill(address);
    await panel.locator('#lookup button').click();
    await panel.getByRole('button',{name:'配对：PC'}).click();
    await confirmation.goto(await receiver.nextUrl());
    await checkLayout(confirmation,'pair');
    await confirmation.getByRole('button',{name:'拒绝'}).click();
    await panel.getByText(/未同意配对/).waitFor();
    assert(!fs.existsSync(path.join(root,'PC','paired-devices.json')));
    await panel.getByRole('button',{name:'配对：PC'}).click();
    await confirmation.goto(await receiver.nextUrl());
    await confirmation.getByRole('button',{name:'允许配对'}).click();
    await panel.getByRole('button',{name:'断开：PC'}).waitFor();
    await panel.getByText('已配对 · 对方未开启同步').waitFor();
    await checkLayout(panel,'paired');
    console.log('Settings, live receiver, IP lookup and approved pairing OK');

    // A fresh picker has no memory of the IP lookup. It must recover the saved
    // address after both daemons restart in the opposite order, without UDP.
    sender.kill();
    receiver.kill();
    await panel.getByText(/本机服务未就绪/).waitFor();
    sender = start('Mac','serve');
    await panel.getByText('本机可接收').waitFor();
    receiver = start('PC','serve');
    const folder = path.join(root,'旅行照片');
    fs.mkdirSync(folder);
    fs.writeFileSync(path.join(folder,'hello & file.txt'),'file transfer');
    fs.writeFileSync(path.join(folder,'test.bin'),Buffer.from([0,255,1]));
    const picker = start('Mac','pick',folder);
    const pick = await context.newPage();
    const pickUrl = await picker.nextUrl();
    await pick.goto(pickUrl);
    const send = pick.getByRole('button',{name:'发送：PC'});
    await send.waitFor();
    console.log('Paired receiver found after both processes restarted without UDP');
    await checkLayout(pick,'send');
    const link = await pick.locator('#url').textContent();
    // Exercise the copy button without touching the tester's system clipboard.
    await pick.evaluate(() => Object.defineProperty(navigator,'clipboard', {value:{
      writeText:async value => { window.copied = value; }
    }}));
    await pick.locator('#copy').click();
    assert.equal(await pick.evaluate(() => window.copied), link);
    await pick.locator('.phone summary').click();
    await pick.locator('#url').waitFor();
    assert.equal((await fetch(new URL('/?t=bad',link))).status,403);
    await phone.goto(link);
    await checkLayout(phone,'phone');
    assert.equal(await phone.locator('.files a').count(),2);
    const fileUrl = await phone.getByText('旅行照片/hello & file.txt').evaluate(span => span.closest('a').href);
    assert.equal(await (await fetch(fileUrl)).text(),'file transfer');
    const zipUrl = await phone.locator('.zip').evaluate(a => a.href);
    const zip = Buffer.from(await (await fetch(zipUrl)).arrayBuffer());
    assert.equal(zip.readUInt32LE(0),0x04034b50);
    assert.equal(zip.readUInt32LE(zip.length-22),0x06054b50);
    await pick.getByText('已下载 2 次').waitFor();
    console.log('Mobile page, token rejection, single download and ZIP OK');

    for (const choice of ['拒绝','仅本次允许','始终允许此设备']) {
      await send.click();
      await confirmation.goto(await receiver.nextUrl());
      await checkLayout(confirmation,'confirmation');
      await confirmation.getByRole('button',{name:choice}).click();
      await pick.getByText(choice === '拒绝' ? /未授权/ : /已发送 2 个文件/).waitFor();
    }
    const received = path.join(root,'PC','incoming');
    const dest = path.join(received,fs.readdirSync(received)[0],'旅行照片');
    assert.equal(fs.readFileSync(path.join(dest,'hello & file.txt'),'utf8'),'file transfer');
    assert.deepEqual(fs.readFileSync(path.join(dest,'test.bin')),Buffer.from([0,255,1]));
    assert.equal(JSON.parse(fs.readFileSync(path.join(root,'PC','trusted-devices.json'))).devices.length,1);
    await pick.locator('#close').click();
    await pick.getByText(/下载链接已失效/).waitFor();
    await wait(300);
    await assert.rejects(fetch(link));
    console.log('Reject, allow once, trust, folder contents and share shutdown OK');

    // A paired PC with a new address should not require another pairing.
    const pcSettings = path.join(root,'PC','settings.json');
    ports.PC = await availablePort();
    receiver.kill();
    await once(receiver,'exit');
    fs.writeFileSync(pcSettings, JSON.stringify({...JSON.parse(fs.readFileSync(pcSettings)),transfer_port:ports.PC}));
    receiver = start('PC','serve');
    await receiver.nextLine(line => line.includes('正在监听'));
    const newAddress = `127.0.0.1:${ports.PC}`;
    await panel.locator('#manual summary').click();
    await panel.locator('#address').fill(newAddress);
    await panel.locator('#lookup button').click();
    await panel.getByText('已找到 PC').waitFor();
    assert.equal(JSON.parse(fs.readFileSync(path.join(root,'Mac','paired-devices.json'))).devices[0].addr,newAddress);
    await panel.getByRole('button',{name:'断开：PC'}).click();
    await panel.getByText('已与 PC 断开').waitFor();
    for (const device of ['Mac','PC']) assert.equal(JSON.parse(fs.readFileSync(path.join(root,device,'paired-devices.json'))).devices.length,0);
    const stale = await context.newPage();
    await stale.goto(await start('Mac','configure').nextUrl());
    await panel.getByRole('button',{name:'使用图标 🍎'}).click();
    await panel.locator('#name').fill('客厅 Mac & 主机');
    await panel.locator('#policy').selectOption('trusted-only');
    await panel.locator('#restartHint').waitFor({state:'hidden'});
    await panel.getByRole('switch').check();
    await panel.locator('#restartHint').waitFor();
    await panel.locator('#port').fill(String(ports.PC));
    await panel.locator('#save').click();
    await panel.getByText(/无法使用此传输端口/).waitFor();
    await panel.locator('#port').fill(String(ports.Mac));
    sender.kill();
    await panel.getByText(/本机服务未就绪/).waitFor();
    await panel.locator('#save').click();
    await panel.getByText(/设置已保存/).waitFor();
    await stale.locator('#name').fill('stale');
    await stale.locator('#save').click();
    await stale.getByText(/设置已在其他窗口更改/).waitFor();
    const saved = JSON.parse(fs.readFileSync(path.join(root,'Mac','settings.json')));
    assert.deepEqual(saved,{device_name:'客厅 Mac & 主机', device_emoji:'🍎',transfer_port:ports.Mac,receive_policy:'trusted-only',clipboard_sync:true});
    assert.deepEqual(errors,[]);
    console.log('Address change, disconnect, offline status, port validation, profile, policy, file sync and conflicting saves OK');
  } finally {
    await browser.close();
  }
}
const timeout = setTimeout(() => { console.error('Panel test timed out'); process.exit(1); }, 60000);
process.on('exit', () => {
  for (const child of processes) if (child.exitCode == null) child.kill();
  fs.rmSync(root,{recursive:true,force:true});
});
main().catch(error => {
  console.error(String(error.stack).replace(/([?&](?:token|t)=)[^\s"&]+/g,'$1<redacted>'));
  process.exitCode = 1;
}).finally(() => {
  clearTimeout(timeout);
  for (const child of processes) if (child.exitCode == null) child.kill();
});
