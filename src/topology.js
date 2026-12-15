'use strict';

// Keep the drawing independent of discovery and actions. The SVG markup below is
// built only from local geometry, fixed icons and numeric slots. Network values
// (including names, labels and titles) go through DOM text/attribute setters.
const drawTopology = (() => {
  const ink = '#34393d', dark = '#24282b', muted = '#737c84';
  const blue = '#4d93cd', amber = '#ffba30';
  const faces = {
    white: ['#f9fafb', '#dfe1e3', '#babdc2'],
    mist: ['#eff1f3', '#ced1d4', '#b2b6ba'],
    steel: ['#d4d7dc', '#9ea5ab', '#777f87'],
  };
  const icons = {
    macos: '<path d="M17.05 12.54a4.68 4.68 0 0 1 2.22-3.97 4.8 4.8 0 0 0-3.77-2.04c-1.67-.18-3.18.98-4.02.98-.85 0-2.14-.96-3.54-.93A5.35 5.35 0 0 0 3.5 9.3c-1.9 3.29-.49 8.15 1.34 10.82.9 1.29 1.96 2.73 3.36 2.68 1.37-.06 1.87-.88 3.54-.88s2.13.88 3.56.84c1.48-.03 2.41-1.3 3.29-2.6a11.65 11.65 0 0 0 1.48-3.03c-.04-.02-3.01-1.16-3.02-4.59zM14.35 4.8A4.83 4.83 0 0 0 15.47 1a5 5 0 0 0-3.36 1.76 4.64 4.64 0 0 0-1.15 3.47 4.12 4.12 0 0 0 3.39-1.43z"/>',
    windows: '<path d="M2 3.7 10.6 2.5v8.8H2zM12 2.3 22 1v10.3H12zM2 12.7h8.6v8.8L2 20.3zM12 12.7h10V23l-10-1.3z"/>',
    other: '<path fill-rule="evenodd" d="M2 3h20v14h-9v2h4v2H7v-2h4v-2H2zM4 5v10h16V5z"/>',
  };
  const icon = platform => icons[platform === 'macos' || platform === 'windows' ? platform : 'other'];

  // All device faces, traces and text share the same two isometric axes.
  const round = n => Math.round(n * 100) / 100;
  const project = ([x, y, z = 0]) => [round((x - y) * 30), round((x + y - 2*z) * 16.65)];
  const points = vertices => vertices.map(p => project(p).join(',')).join(' ');
  const move = (x, y, body, attrs = '') => `<g transform="translate(${x} ${y})" ${attrs}>${body}</g>`;
  const at = (x, y, z, body, attrs) => move(...project([x, y, z]), body, attrs);
  const polygon = (pts, fill, stroke = ink, width = 1.65, attrs = '') =>
    `<polygon points="${points(pts)}" fill="${fill}" stroke="${stroke}" stroke-width="${width}" ${attrs}/>`;
  const line = (pts, color = ink, width = 1.65, attrs = '') =>
    `<polyline points="${points(pts)}" fill="none" stroke="${color}" stroke-width="${width}" ${attrs}/>`;
  const tile = (x, y, w, d, z, fill, stroke = 'none', width, attrs) =>
    polygon([[x,y,z],[x+w,y,z],[x+w,y+d,z],[x,y+d,z]], fill, stroke, width, attrs);
  const front = (x, y, z, w, h, fill, stroke = 'none', width) =>
    polygon([[x,y,z],[x+w,y,z],[x+w,y,z+h],[x,y,z+h]], fill, stroke, width);
  const dot = (x, y, z, r, fill, stroke = 'none') =>
    at(x, y, z, `<circle r="${r}" fill="${fill}" stroke="${stroke}" stroke-width="1.3"/>`);
  const flat = (x, y, z, body, dir = 1) =>
    at(x, y, z, `<g transform="matrix(.873 ${dir*.4845} ${-dir*.873} .4845 0 0)">${body}</g>`);

  function box(x, y, z, w, d, h, colors = faces.white, width = 1.8) {
    const a = x+w, b = y+d, c = z+h;
    return front(x, b, z, w, h, colors[1], ink, width)
      + polygon([[a,b,z],[a,y,z],[a,y,c],[a,b,c]], colors[2], ink, width)
      + tile(x, y, w, d, c, colors[0], ink, width);
  }

  function board(w, d, regions) {
    let sheet = polygon([[0,d],[w,d],[w,d,-.17],[0,d,-.17]], '#f3f4f5', '#adb5bc', 1.15)
      + polygon([[w,0],[w,d],[w,d,-.17],[w,0,-.17]], '#d8dbde', '#a4aab0', 1.15)
      + tile(0, 0, w, d, 0, '#fff', '#c2c9cf', 1.15);
    for (const [x,y,width,depth] of regions) {
      const a = x+width, b = y+depth, c = .54;
      sheet += polygon([[x+c,y],[a-c,y],[a,y+c],[a,b-c],[a-c,b],[x+c,b],[x,b-c],[x,y+c]],
        '#eaeced', '#c2c8cd', 1.09);
    }
    const grid = (pts, i) => line(pts, i%4 ? '#dde2e6' : '#c5ccd2', i%4 ? 1.03 : 1.32);
    for (let i = 1; i < w; i++) sheet += grid([[i,0],[i,d]], i);
    for (let j = 1; j < d; j++) sheet += grid([[0,j],[w,j]], j);
    return sheet;
  }

  function keyboard(x, y, z, w, d, rows) {
    const dx = w/13, dy = d/rows;
    let keys = '';
    for (let j = 0; j < rows; j++) {
      for (let i = 0; i < 13; i++) {
        if (j === rows-1 && i > 3 && i < 10) continue;
        const span = j === rows-1 && i === 3 ? 7 : 1;
        keys += tile(x+dx*i, y+dy*j, dx*span-.038, dy-.04, z, '#f7f8f8', '#575e66', .77);
      }
    }
    return keys;
  }

  function screen(x, y, z, w, h, platform, mirror) {
    const dir = mirror ? -1 : 1;
    return front(x, y, z, w, h, blue, ink, 1.6)
      + at(x+w/2, y, z+h*.512, `<g transform="matrix(${dir} ${dir*.555} 0 1 0 0) scale(1.4) translate(-12 -12)" fill="white">${icon(platform)}</g>`);
  }

  function laptop(platform, mirror) {
    return tile(-1.93,-1.07,4.08,2.7,0,'#242b3324')
      + box(-2,-1.28,.01,4,2.63,.198,faces.mist)
      + keyboard(-1.84,-.868,.216,3.66,1.26,5)
      + tile(-.66,.51,1.32,.681,.217,'#e2e5e8','#6a7076',1.05)
      + front(-.52,1.35,.125,1.04,.081,'#656c72')
      + line([[2,.2,.11],[2,-.11,.11]],ink,2.55) + line([[2,-.24,.11],[2,-.55,.11]],ink,2.55)
      + box(-2,-1.29,.225,4,.18,2.697,faces.white,1.95)
      + screen(-1.822,-1.108,.436,3.644,2.308,platform,mirror)
      + dot(0,-1.097,2.83,1.41,dark);
  }

  function desktop(platform, mirror) {
    let art = tile(-2,-.45,3.27,1,0,'#222a361d')
      + box(-1.47,-.92,.005,1.6,.903,.132,faces.mist,1.48)
      + box(-.906,-.82,.148,.454,.31,.886,faces.steel,1.61)
      + box(-2.61,-.964,.803,3.91,.262,2.54,faces.white,1.92)
      + screen(-2.45,-.701,1.099,3.59,2.088,platform,mirror)
      + dot(.956,-.7,.94,1.45,ink)
      + tile(1.53,-1.242,1.01,1.94,0,'#15171b21')
      + box(1.558,-1.465,0,.939,1.866,2.523,faces.mist,1.72)
      + front(1.687,.403,2.09,.67,.105,ink) + front(1.687,.403,1.833,.67,.09,'#878f97')
      + dot(2.02,.404,1.392,3.4,'#f9fbfa',ink);
    for (let i = 0; i < 4; i++) art += line([[1.739,.403,.297+.115*i],[2.32,.403,.297+.115*i]],'#82898f',1.13);
    return art + box(-2.296,.401,.006,3.216,1.037,.124,faces.mist,1.41)
      + keyboard(-2.178,.524,.135,3.023,.86,4)
      + box(1.318,.84,.004,.496,.758,.184,faces.white,1.35)
      + line([[1.56,.915,.2],[1.56,1.124,.2]],ink,1.31);
  }

  function machine(device, scale, local) {
    const notebook = device.platform === 'macos' || (local && device.platform !== 'windows');
    const art = notebook ? laptop(device.platform, local) : desktop(device.platform, local);
    return `<g class="unit" transform="scale(${local ? -scale : scale} ${scale})">${art}</g>`;
  }

  function parcel() {
    return tile(-.84,-.83,1.92,1.91,0,'#22283127') + box(-.94,-.94,.01,1.88,1.88,.552)
      + flat(0,0,.57,`<g fill="${blue}" stroke="#337ebc" stroke-width="1.2"><path d="M-21 14V-15H-4L1-10H21V14Z"/><path fill="white" stroke="none" d="M-17-6H18V5H-17Z"/><path d="M-21 14L-17 -4H25L20 14Z"/></g>`);
  }

  function moduleBlock(device) {
    return `<g class="unit">` + box(-1,-1,0,2,2,.82,faces.mist,1.84)
      + flat(0,0,.831,`<path d="M-21-21h42v42h-42z" fill="${blue}"/><g transform="scale(1.33) translate(-12 -12)" fill="white">${icon(device.platform)}</g>`)
      + '</g>';
  }

  const caption = (x, y, label, size, color, dir = 1) => flat(x,y,.03,
    `<text font-size="${size}" fill="${color}" dominant-baseline="central" text-anchor="middle">${label}</text>`, dir);

  function label(x, y, device, dir, compact = false) {
    const width = compact ? 5.65 : 6.1;
    const w = dir === 1 ? width : 1.14, h = dir === 1 ? 1.14 : width;
    const a = dir === 1 ? x : x+1.2;
    const b = dir === 1 ? y+(compact ? -1.28 : 1.24) : y;
    return caption(x,y,'<tspan class="name"/>',compact ? 26 : 28,device?.online ? dark : muted,dir)
      + tile(a-w/2,b-h/2,w,h,.02,device?.online ? blue : '#929da7')
      + caption(a,b,'<tspan class="ip"/>',compact ? 18 : 19.5,'white',dir);
  }

  function arrow(from, to, color) {
    const [x,y] = project(from), [a,b] = project(to);
    const angle = Math.atan2(b-y,a-x)*180/Math.PI;
    return `<path d="M0 0 -14 -5.3 -11 0 -14 5.3Z" transform="translate(${a} ${b}) rotate(${angle})" fill="${color}"/>`;
  }

  const packets = route => line(route, '#1682db', 4, 'class="packets" stroke-dasharray="5 35"');
  const hotspot = (slot, body, offline = false) =>
    `<g role="button" tabindex="0" data-slot="${slot}" class="hotspot${offline ? ' offline' : ''}"><title></title>${body}</g>`;

  function direct({local, peers, live, sending, portrait, state}) {
    const peer = peers[0];
    const color = live ? dark : '#939ca6';
    const [cx,cy] = portrait ? [11.52,9.15] : [10,8];
    const route = portrait ? [[5.59,3.33],[cx,3.33],[cx,15.08],[17.18,15.08]]
      : [[6.61,11.08],[cx,11.08],[cx,4.92],[peer?.platform === 'macos' ? 12.42 : 12.88,4.92]];
    let body = portrait ? board(8,8,[[.5,.7,7,6.82]]) + at(16,11,0,board(8,8,[[.5,.5,7,7]]))
      : board(20,16,[[1,7,8,8],[11,1,8.5,8]]);
    let cable = line(route,color,2.25,live ? '' : 'stroke-dasharray="6 7"')
      + dot(...route[1],0,3.8,color) + dot(...route[2],0,3.8,color);
    if (live) {
      const stripe = [[0,-2.88],[-1.12,-1.89],[-.62,-1.89],[-.62,1.89],[-1.12,1.89],
        [0,2.88],[1.12,1.89],[.62,1.89],[.62,-1.89],[1.12,-1.89]];
      if (sending) stripe.splice(3,4,[-.62,2.88],[.62,2.88]);
      cable += polygon(stripe.map(([x,y]) => [cx+x,cy+(portrait ? -y : y)]),amber,'none');
      cable += arrow(route[2],route[3],dark) + (sending ? packets(route) : arrow(route[1],route[0],dark));
    }
    cable += caption(cx+1.56,cy,state,23,live ? '#bd7904' : muted,-1) + at(cx,cy,0,parcel(),'class="unit"');
    body += hotspot('link', line(route,'transparent',36) + cable);
    const left = portrait ? [0,0,3.79,3.04,4,5.98] : [1,7,4.93,10.25,5,13.5];
    const right = portrait ? [16,11,19.18,15.12,22.19,15.12] : [11,1,14.68,4.96,17.98,5.08];
    function endpoint([x,y,px,py,tx,ty], device, here) {
      const art = device ? machine(device, here ? 1.1 : 1, here)
        : tile(-2,-2,4,4,0,'#f7fafc','#8097ab',2.5,'stroke-dasharray="8 7" class="unit"')
          + flat(0,0,.1,'<path d="M-22 0h44M0 -22v44" stroke="#477ca9" stroke-width="6"/>');
      return tile(x,y,8,8,0,'transparent') + at(px,py,0,art) + label(tx,ty,device,here ? 1 : -1);
    }
    body += hotspot('local', endpoint(left,local,true), !local.online);
    body += hotspot(peer ? 0 : 'find', endpoint(right,peer,false), peer && !peer.online);
    return portrait ? ['0 0 680 837', move(263,83,body)] : ['0 0 1200 672', move(540,32,body)];
  }

  // A branch is a visual selection, not an extra hop in the transfer.
  function network({local, peers, selected, live, sending}) {
    const slots = peers.length === 2 ? [9.6,17.48] : [7.25,13.54,19.85];
    const x = slots[selected], hub = 13.54, y = 8.38;
    const stem = [[6.09,11.4],[hub,11.4],[hub,y]];
    let body = board(23,16,[[1,7.8,8,7.45],[4.22,.64,18.68,6.28]])
      + tile(x-2.88,3.67,5.76,3.24,0,live ? '#ffbe38' : '#d2d8dd')
      + line(stem,ink,2.1) + line([[slots[0],y],[slots.at(-1),y]],ink,2.1);
    for (const [i,u] of slots.entries()) {
      const route = [[u,y],[u,6.32]];
      const online = peers[i].online && local.online, color = online ? ink : '#939ca6';
      body += line(route,color,2.05,online ? '' : 'stroke-dasharray="5 5"')
        + arrow(...route,color) + dot(u,y,0,4.5,color);
    }
    if (live) {
      const route = [...stem,[x,y],[x,6.32]];
      body += line(route,'#f7ac21',4.7) + arrow([x,y],[x,6.32],dark) + dot(x,y,0,4.3,ink);
      if (sending) body += packets(route);
    }
    body += dot(hub,y,0,4.7,ink);
    body += hotspot('local',tile(1,7.81,8,7.4,0,'transparent')
      + at(4.75,10.46,0,machine(local,1.05,true)) + label(5,13.46,local,1), !local.online);
    body += hotspot('link',at(hub,11.4,0,parcel(),'class="unit"')
      + caption(15.82,11.48,sending ? '发送中' : '局域网',23,'#337ebc'));
    for (const [i,u] of slots.entries()) {
      const peer = peers[i];
      body += hotspot(i,tile(u-3.04,.55,6.08,6.45,0,'transparent')
        + label(u,2.54,peer,1,true) + at(u,5.25,0,moduleBlock(peer)), !peer.online);
    }
    return ['0 0 1268 708', move(529,29,body)];
  }

  const segmenter = Intl.Segmenter && new Intl.Segmenter();
  function fitText(node, name, maxWidth) {
    // Measure in SVG units; shorten long labels without splitting joined emoji.
    node.textContent = name;
    if (node.getComputedTextLength() <= maxWidth) return;
    const chars = segmenter ? Array.from(segmenter.segment(name), s => s.segment) : Array.from(name);
    let lo = 0, hi = Math.min(chars.length, 48);
    const prefix = n => chars.slice(0,n).join('') + '…';
    while (lo < hi) {
      const mid = Math.ceil((lo+hi)/2);
      node.textContent = prefix(mid);
      if (node.getComputedTextLength() <= maxWidth) lo = mid;
      else hi = mid - 1;
    }
    node.textContent = prefix(lo);
  }

  return (root, model) => {
    const {local, peers, selected, settings, failed} = model;
    const multi = peers.length > 1;
    const [view, body] = multi ? network(model) : direct(model);
    root.innerHTML = `<svg viewBox="${view}" role="group" aria-label="局域网设备拓扑" stroke-linejoin="round" stroke-linecap="round">${body}</svg>`;
    for (const group of root.querySelectorAll('[data-slot]')) {
      const slot = group.dataset.slot, here = slot === 'local';
      const device = here ? local : peers[Number(slot)];
      let title = slot === 'find' ? '按 IP 地址查找' : '查看附近设备';
      if (device) {
        const action = here ? (settings ? '本机设置' : '待发送文件') : (device.online ? '选择设备' : '离线');
        title = `${device.name}，${device.addr || '地址未知'}，${action}`;
        if (!here) group.setAttribute('aria-pressed', String(Number(slot) === selected));
      }
      group.setAttribute('aria-label', title);
      group.querySelector('title').textContent = title;
      if (slot === 'link') continue;
      const ip = device?.addr?.replace(/:\d+$/, '') || '暂无地址';
      const address = failed ? '连接中断' : !device ? '输入 IP' : !here && !device.online ? '离线' : ip;
      const compact = multi && !here;
      fitText(group.querySelector('.name'), device?.name || '查找设备', compact ? 192 : 233);
      fitText(group.querySelector('.ip'), address, compact ? 185 : 198);
    }
  };
})();
