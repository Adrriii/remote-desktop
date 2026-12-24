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
    ...(step === 'installing' ? [installing()] : data ? overview() : [setup()]),
  ].filter(Boolean));
  main.querySelector('[autofocus]')?.focus();
}

let asked = 0; // when the app was told to update
function update() {
  const known = `You have ${data.version}, the new one is ${LATEST}.`;
  const text = (title, small) => h('p', {}, title, h('small', {}, small));
  // From 0.2 on the app does it alone. The button is for when that does not get anywhere.
  if (data.sharing) {
    if (!asked) {
      asked = Date.now();
      call('/update', { method: 'POST' }).catch(() => {});
    }
    if (data.update === 'waiting') return h('div', { class: 'note' }, text(`Version ${LATEST} is ready.`, 'It is installed as soon as nobody is connected to this device.'));
    if (Date.now() - asked < 180000) return h('div', { class: 'note' }, h('p', { class: 'waiting' }, `Updating to version ${LATEST}`));
  }
  return h('div', { class: 'note' }, text('A new version is ready.', `${known} Your devices stay paired.`), install('Update'));
}

function device({ id, name, icon: shape, state, on, open, tools = true, guest = false, action }) {
  // A device can be in both lists.
  const key = guest ? `guest ${id}` : id;
  if (editing === key) {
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
      h('button', { title: 'Rename', 'aria-label': `Rename ${name}`, onclick: () => { editing = key; draw(); } }, icon('pencil')),
      h('button', { title: 'Remove', 'aria-label': `Remove ${name}`, onclick: () => remove(id, name, guest) }, icon('bin'))),
    action && h('div', { class: 'tools' }, h('button', { class: 'plain', onclick: () => act(action[1]) }, action[0])));
}

function overview() {
  // Version 0.1 could only open or only be opened; updating brings the rest.
  const old = !data.sharing;
  const list = data.devices.map(d => device({
    id: d.id, name: d.name, icon: 'screen', on: d.online, tools: d.paired,
    state: opening === d.id ? 'Opening…' : !d.paired ? 'New. Click “Let a new device in” on it, then open it here' : d.online ? 'Online' : 'Offline',
    open: () => open(d.id),
  }));
  const viewer = data.paired?.find(p => p.id === data.viewer || p.name === data.viewer);
  const mine = data.viewer ? [`${viewer?.name || 'A device'} is connected`, !old && ['Disconnect', '/disconnect']]
    : { ask: ['Has to be allowed once before other devices can open it', ['Allow', '/share']],
      asks: ['Ready. Its desktop asks for permission each time it is opened'],
      no: ['Other devices cannot open it: its desktop does not support that. On Wayland, GNOME and KDE Plasma do'] }[data.sharing] || ['Ready to be opened from your paired devices'];
  return [
    !(old && data.host) && h('section', {}, h('h2', {}, 'Remote devices'),
      list.length ? h('ul', { class: 'devices' }, list)
        : h('p', { class: 'lead' }, 'No other computer found on this network yet. They appear here by themselves once remote-desktop is installed on them.')),
    !(old && !data.host) && h('section', {}, h('h2', {}, 'This device'),
      h('ul', { class: 'devices' }, device({ id: 'me', name: data.name, icon: 'screen', on: !['ask', 'no'].includes(data.sharing), tools: false, state: mine[0], action: mine[1] }))),
    data.paired?.length > 0 && h('section', {}, h('h2', {}, 'Can open this device'),
      h('ul', { class: 'devices' }, data.paired.map(p => device({ ...p, icon: 'screen', on: p === viewer, guest: true, state: p === viewer ? 'Connected' : 'Paired' })))),
    h('section', {}, h('h2', {}, 'Add another computer'),
      h('p', { class: 'lead' }, `Open ${location.host} on it and click Install.${data.adding == null ? '' : ' Then let it in here, once.'}`),
      data.adding === true && h('div', { class: 'note' },
        h('p', { class: 'waiting' }, h('span', {}, 'Waiting for the new device', h('small', {}, `On it, open ${data.name} from this page and type the PIN that shows up here. Both can then open each other.`))),
        h('button', { class: 'plain', onclick: () => act('/letin?stop=1') }, 'Cancel')),
      data.adding === false && data.sharing !== 'no' && h('div', { class: 'buttons' }, h('button', { onclick: () => act('/letin') }, 'Let a new device in')),
      !(old && data.host) && (editing === 'address' ? byAddress() : h('button', { class: 'link', onclick: () => { editing = 'address'; draw(); } }, 'Not in the list? Connect with its address'))),
  ].filter(Boolean);
}

function byAddress() {
  return h('form', {
    class: 'address',
    onsubmit: e => { e.preventDefault(); const a = new FormData(e.target).get('address').trim(); editing = null; act(`/open?address=${encodeURIComponent(a)}`); },
    onkeydown: e => { if (e.key === 'Escape') { editing = null; draw(); } },
  }, h('input', { name: 'address', placeholder: '192.168.1.20', 'aria-label': 'Address of the computer', required: true, autofocus: true, autocomplete: 'off', spellcheck: 'false' }),
  h('button', {}, 'Connect'), h('button', { type: 'button', class: 'plain', onclick: () => { editing = null; draw(); } }, 'Cancel'));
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
    return h('section', {}, h('h2', {}, 'All your computers, from any of them'),
      h('p', { class: 'lead' }, `Open ${location.host} on each Windows or Linux computer and click Install. This device is not supported.`));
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
    h('h2', {}, 'All your computers, from any of them'),
    h('p', { class: 'lead' }, 'Install remote-desktop on each of your Windows and Linux computers. Any of them can then open the others. They need to be on the same network.'),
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
    item('Click Install', h('p', {}, 'Windows asks once for permission, so that your other devices can reach this one.')),
    item('Come back here', allow || h('p', {}, 'This page continues by itself.')),
  ] : [
    item('Open the downloaded file', h('p', {}, 'It is in your browser’s downloads. Your software app opens.')),
    item('Click Install', h('p', {}, 'It asks for your password, as for any app.')),
    item('Start it', h('p', {}, 'Your browser asks whether to open remote-desktop: say yes.'), allow, h('div', { class: 'buttons' }, h('a', { class: 'button', href: 'remote-desktop:ready' }, 'Start'))),
    item('Allow it to be opened', h('p', {}, 'Some desktops ask once: choose the screens, turn on “Allow Remote Interaction” if it is there, then click Share.')),
  ];
  return h('section', {}, h('h2', {}, os === 'windows' ? 'Three clicks left' : 'Almost there'), h('ol', { class: 'steps' }, steps), h('p', { class: 'waiting' }, 'Waiting for the app on this computer'), cancel);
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

function remove(id, name, guest) {
  const d = document.getElementById('ask');
  d.querySelector('h2').textContent = `Remove ${name}?`;
  d.querySelector('p').textContent = guest || data.host ? 'It can no longer open this device until you pair it again with a PIN.' : 'To open it again you will need a new PIN from its screen.';
  d.querySelector('[value=yes]').textContent = 'Remove';
  d.returnValue = '';
  d.onclose = () => { if (d.returnValue === 'yes') act(`/forget?id=${id}${guest ? '&guest=1' : ''}`); };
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
