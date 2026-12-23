// The page asks the app on this computer which devices it knows, and tells it which one to open.
// Nothing about the devices is sent to the server this page came from.
const LATEST = 'dev';
const APP = 'http://127.0.0.1:47821';

const agent = navigator.userAgent;
const os = /Android|iPhone|iPad|Mac OS X|CrOS/.test(agent) ? 'other' : /Windows/.test(agent) ? 'windows' : /Linux/.test(agent) ? 'linux' : 'other';
const files = {
  windows: 'download/remote-desktop.exe',
  deb: 'download/remote-desktop.deb',
  rpm: 'download/remote-desktop.rpm',
  arch: 'download/remote-desktop.pkg.tar.gz',
};
const kinds = { deb: 'Ubuntu, Debian, Mint', rpm: 'Fedora, openSUSE', arch: 'Arch, Manjaro' };

const main = document.getElementById('main');
const memory = {
  get: k => { try { return localStorage.getItem(k); } catch { return null; } },
  set: (k, v) => { try { localStorage.setItem(k, v); } catch { /* private window */ } },
};

let data = null;        // the app's last answer
let access = 'granted'; // whether the browser lets this page reach the app: granted, prompt or denied
let step = 'start';     // start, or installing once the download has begun
let editing = null;     // id of the device being renamed, or 'address' while one is typed
let opening = null;     // id of the device being opened
let trouble = '';
let asking = false;
let shown = '';

// ---------------------------------------------------------------- drawing

function h(tag, props = {}, ...children) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (v === true) e.setAttribute(k, '');
    else if (v !== false && v != null) e.setAttribute(k, v);
  }
  e.append(...children.flat().filter(c => c != null && c !== false));
  return e;
}

const shapes = {
  screen: 'M3 5.5A1.5 1.5 0 0 1 4.5 4h15A1.5 1.5 0 0 1 21 5.5v9a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 14.5zM12 16v4M8 20h8',
  laptop: 'M5 6.5A1.5 1.5 0 0 1 6.5 5h11A1.5 1.5 0 0 1 19 6.5V15H5zM2.5 18.5h19',
  pencil: 'M4 20l1-4.5L16.5 4 20 7.5 8.5 19zM14 6.5L17.5 10',
  bin: 'M4.5 7h15M9.5 7V4.5h5V7M6.5 7l1 12.5h9l1-12.5M10 11v5M14 11v5',
  down: 'M12 4v11M7 10.5l5 5 5-5M5 20h14',
};
function icon(name) {
  const s = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  s.setAttribute('viewBox', '0 0 24 24');
  s.setAttribute('aria-hidden', 'true');
  const p = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  p.setAttribute('d', shapes[name]);
  s.append(p);
  return s;
}

function draw() {
  const now = JSON.stringify([data, access, step, editing, opening, trouble]);
  if (now === shown) return;
  shown = now;
  main.replaceChildren(...[
    trouble && h('p', { class: 'trouble', role: 'alert' }, trouble),
    data && LATEST !== 'dev' && data.version !== LATEST && step === 'start' && update(),
    ...(step === 'installing' ? [installing()] : data ? (data.host ? pc() : laptop()) : [setup()]),
  ].filter(Boolean));
  main.querySelector('[autofocus]')?.focus();
}

function update() {
  return h('div', { class: 'note' },
    h('p', {}, 'A new version is ready.', h('small', {}, `You have ${data.version}, the new one is ${LATEST}. Your devices stay paired.`)),
    install('Update'));
}

function device({ id, name, icon: shape, state, on, open, tools = true }) {
  if (editing === id) {
    return h('li', { class: 'device' }, h('form', {
      onsubmit: e => { e.preventDefault(); rename(id, new FormData(e.target).get('name').trim()); },
      onkeydown: e => { if (e.key === 'Escape') { editing = null; draw(); } },
    }, h('input', { name: 'name', value: name, 'aria-label': 'Name', maxlength: 40, required: true, autofocus: true }),
    h('button', {}, 'Save'), h('button', { type: 'button', class: 'plain', onclick: () => { editing = null; draw(); } }, 'Cancel')));
  }
  const words = h('span', { class: 'words' }, h('span', { class: 'name' }, name), h('span', { class: on ? 'state on' : 'state' }, state));
  return h('li', { class: on ? 'device' : 'device off' },
    h(open ? 'button' : 'div', { class: 'open', onclick: open }, icon(shape), words),
    tools && h('div', { class: 'tools' },
      h('button', { title: 'Rename', 'aria-label': `Rename ${name}`, onclick: () => { editing = id; draw(); } }, icon('pencil')),
      h('button', { title: 'Remove', 'aria-label': `Remove ${name}`, onclick: () => remove(id, name) }, icon('bin'))));
}

// On the computer that views: its PCs, one click to open.
function laptop() {
  const list = data.devices.map(d => device({
    id: d.id, name: d.name, icon: 'screen', on: d.online, tools: d.paired,
    state: opening === d.id ? 'Opening…' : !d.paired ? 'New. Its screen will show a PIN to type here' : d.online ? 'Online' : 'Offline',
    open: () => open(d.id),
  }));
  return [
    h('section', {}, h('h2', {}, 'Remote devices'),
      list.length ? h('ul', { class: 'devices' }, list)
        : h('p', { class: 'lead' }, 'No PC found on this network yet. PCs appear here by themselves once remote-desktop is installed on them.')),
    h('section', {}, h('h2', {}, 'Set up another PC'),
      h('p', { class: 'lead' }, `On the Windows PC, open ${location.host} and click Install.`),
      editing === 'address' ? byAddress() : h('button', { class: 'link', onclick: () => { editing = 'address'; draw(); } }, 'PC not in the list? Connect with its address')),
  ];
}

function byAddress() {
  return h('form', {
    class: 'address',
    onsubmit: e => { e.preventDefault(); const a = new FormData(e.target).get('address').trim(); editing = null; act(`/open?address=${encodeURIComponent(a)}`); },
    onkeydown: e => { if (e.key === 'Escape') { editing = null; draw(); } },
  }, h('input', { name: 'address', placeholder: '192.168.1.20', 'aria-label': 'Address of the PC', required: true, autofocus: true, autocomplete: 'off', spellcheck: 'false' }),
  h('button', {}, 'Connect'), h('button', { type: 'button', class: 'plain', onclick: () => { editing = null; draw(); } }, 'Cancel'));
}

// On the PC: whether it can be reached and by whom.
function pc() {
  return [
    h('section', {}, h('h2', {}, 'This device'),
      h('ul', { class: 'devices' }, device({
        id: 'me', name: data.name, icon: 'screen', on: true, tools: false,
        state: data.viewer ? `${data.viewer} is connected` : 'Ready to be opened from your laptop',
      }))),
    data.paired.length > 0 && h('section', {}, h('h2', {}, 'Paired laptops'),
      h('ul', { class: 'devices' }, data.paired.map(p => device({ ...p, icon: 'laptop', on: data.viewer === p.name, state: data.viewer === p.name ? 'Connected' : 'Can open this PC' })))),
    h('section', {}, h('h2', {}, data.paired.length ? 'Set up another laptop' : 'Now set up your laptop'),
      h('p', { class: 'lead' }, `On the Linux laptop, open ${location.host} and click Install. This PC then shows up there.`)),
  ].filter(Boolean);
}

function kind() {
  const k = memory.get('kind');
  return k in kinds ? k : /Fedora/.test(agent) ? 'rpm' : 'deb';
}

function install(label) {
  const start = () => { step = 'installing'; memory.set('installed', '1'); draw(); listen(); };
  if (os === 'windows') return h('a', { class: 'button', href: files.windows, download: true, onclick: start }, icon('down'), label);
  const button = h('a', { class: 'button', href: files[kind()], download: true, onclick: start }, icon('down'), label);
  const choice = h('select', { 'aria-label': 'Your Linux', onchange: e => { memory.set('kind', e.target.value); button.href = files[e.target.value]; } },
    Object.entries(kinds).map(([k, v]) => h('option', { value: k, selected: k === kind() }, v)));
  return h('div', { class: 'buttons' }, button, choice);
}

function setup() {
  if (os === 'other') {
    return h('section', {}, h('h2', {}, 'Your Windows PC, on your Linux laptop'),
      h('p', { class: 'lead' }, `Open ${location.host} on the PC and on the laptop, and click Install on each. This device cannot be used with it.`));
  }
  if (access === 'denied' && memory.get('installed')) {
    return h('section', {}, h('h2', {}, 'Your browser is blocking the app'),
      h('p', { class: 'lead' }, 'This page has to talk to remote-desktop on this computer. Click the icon left of the address, allow access to apps on this device (or the local network), then reload.'),
      h('div', { class: 'buttons' }, h('button', { onclick: () => location.reload() }, 'Reload'),
        h('button', { class: 'plain', onclick: () => { memory.set('installed', ''); shown = ''; draw(); } }, 'Install again')));
  }
  if (memory.get('installed')) {
    return h('section', {}, h('h2', {}, 'remote-desktop is not running'),
      h('p', { class: 'lead' }, access === 'prompt' ? 'If your browser asks whether this page may reach apps on this device, choose Allow.' : 'Start it and your devices appear here.'),
      h('div', { class: 'buttons' }, h('a', { class: 'button', href: 'remote-desktop:ready' }, 'Start'),
        h('button', { class: 'plain', onclick: () => { memory.set('installed', ''); shown = ''; draw(); } }, 'Install again')));
  }
  return h('section', {},
    h('h2', {}, os === 'windows' ? 'Open this PC from your laptop' : 'Open your PC from this laptop'),
    h('p', { class: 'lead' }, os === 'windows'
      ? 'Install remote-desktop here, then on your Linux laptop. Both need to be on the same network.'
      : 'Install remote-desktop here and on your Windows PC. Both need to be on the same network.'),
    install('Install'),
    h('p', { class: 'lead' }, h('button', { class: 'link', onclick: () => { memory.set('installed', '1'); listen(); shown = ''; draw(); } }, 'Already installed on this computer')));
}

function installing() {
  const item = (title, ...rest) => h('li', {}, h('h3', {}, title), rest);
  const allow = access === 'prompt' ? h('p', {}, 'When your browser asks whether this page may reach apps on this device, choose Allow.')
    : access === 'denied' && h('p', { class: 'trouble' }, 'Your browser blocks this page from reaching the app. Click the icon left of the address, allow access to apps on this device, then reload.');
  const cancel = h('button', { class: 'link', onclick: () => { step = 'start'; if (!data) memory.set('installed', ''); draw(); } }, 'Back');
  const steps = os === 'windows' ? [
    item('Open remote-desktop.exe', h('p', {}, 'It is in your browser’s downloads. Windows does not know this app yet: if it says it protected your PC, choose More info, then Run anyway.')),
    item('Click Install', h('p', {}, 'Windows asks once for permission, so that your laptop can reach this PC.')),
    item('Come back here', allow || h('p', {}, 'This page continues by itself.')),
  ] : [
    item('Open the downloaded file', h('p', {}, 'It is in your browser’s downloads. Your software app opens.')),
    item('Click Install', h('p', {}, 'It asks for your password, as for any app.')),
    item('Start it', h('p', {}, 'Your browser asks whether to open remote-desktop: say yes.'), allow, h('div', { class: 'buttons' }, h('a', { class: 'button', href: 'remote-desktop:ready' }, 'Start'))),
  ];
  return h('section', {}, h('h2', {}, 'Three clicks left'), h('ol', { class: 'steps' }, steps), h('p', { class: 'waiting' }, 'Waiting for the app on this computer'), cancel);
}

// ---------------------------------------------------------------- talking to the app

async function call(path, options = {}) {
  // While the browser asks for permission the request waits, so it must not time out.
  const signal = access === 'prompt' ? undefined : AbortSignal.timeout(4000);
  const r = await fetch(APP + path, { ...options, signal, cache: 'no-store' });
  const body = await r.json();
  if (!r.ok) throw new Error(body.error || 'The app did not accept that.');
  return body;
}

async function look() {
  if (asking) return;
  asking = true;
  try {
    const before = data?.version;
    data = await call('/devices');
    memory.set('installed', '1');
    if (step === 'installing' && (LATEST === 'dev' || data.version === LATEST || before == null)) step = 'start';
  } catch {
    data = null;
  }
  asking = false;
  await permission();
  if (!editing) draw();
}

async function act(path) {
  trouble = '';
  try {
    await call(path, { method: 'POST' });
  } catch (e) {
    trouble = e instanceof TypeError || e.name === 'TimeoutError' ? 'The app on this computer does not answer.' : e.message;
  }
  await look();
}

async function open(id) {
  if (opening) return;
  opening = id;
  draw();
  setTimeout(() => { opening = null; draw(); }, 4000);
  await act(`/open?id=${id}`);
}

async function rename(id, name) {
  editing = null;
  if (name) await act(`/rename?id=${id}&name=${encodeURIComponent(name)}`);
}

function remove(id, name) {
  const d = document.getElementById('ask');
  d.querySelector('h2').textContent = `Remove ${name}?`;
  d.querySelector('p').textContent = data.host ? 'It can no longer open this PC until you pair it again with a PIN.' : 'To open it again you will need a new PIN from its screen.';
  d.querySelector('[value=yes]').textContent = 'Remove';
  d.returnValue = '';
  d.onclose = () => { if (d.returnValue === 'yes') act(`/forget?id=${id}`); };
  d.showModal();
}

async function permission() {
  for (const name of ['loopback-network', 'local-network-access']) {
    try {
      access = (await navigator.permissions.query({ name })).state;
      return;
    } catch { /* this browser has no such permission */ }
  }
}

let timer = 0;
function listen() {
  if (timer) return;
  look();
  timer = setInterval(() => { if (!document.hidden) look(); }, 3000);
}
document.addEventListener('visibilitychange', () => { if (timer && !document.hidden) look(); });

(async () => {
  if (os !== 'other') {
    await permission();
    // Asking the browser for permission before there is an app to talk to would only confuse.
    if (access === 'granted' || memory.get('installed')) listen();
  }
  if (!timer) draw();
  else setTimeout(draw, 700); // nearly always the app has answered by then
})();
