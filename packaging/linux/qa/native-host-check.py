#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Drive the packaged native-messaging host as a browser does, without a browser.

  native-host-check.py register <browser,...>      register, then check every file the browsers would read
  native-host-check.py refuse                      callers and frames that must be refused
  native-host-check.py pair <state-file>           ask VoltGet to pair (approve it in the window within 60 s)
  native-host-check.py handoff <state-file> <url>  hand one download over, with a cookie and a redirect's address
  native-host-check.py media <state-file> <page> [<hls|dash> <address>]  have the page's media analysed, download one choice
  native-host-check.py unregister <browser,...>

It reads the manifest where the browser reads it and starts the program that manifest names, with the arguments and
the 32-bit length framing Chromium and Firefox use. It is NOT a browser test: it says nothing about the extension's
own code or about a browser's sandbox. Exit 1 when a check fails.
"""
import json, os, stat, struct, subprocess, sys, time, uuid
NAME = 'com.voltget.native'
CFG = os.environ.get('XDG_CONFIG_HOME') or os.path.expanduser('~/.config')
PLACES = {
    'chrome': f'{CFG}/google-chrome/NativeMessagingHosts', 'chromium': f'{CFG}/chromium/NativeMessagingHosts',
    'edge': f'{CFG}/microsoft-edge/NativeMessagingHosts', 'brave': f'{CFG}/BraveSoftware/Brave-Browser/NativeMessagingHosts',
    'opera': f'{CFG}/opera/NativeMessagingHosts', 'vivaldi': f'{CFG}/vivaldi/NativeMessagingHosts',
    'firefox': os.path.expanduser('~/.mozilla/native-messaging-hosts'),
}
LIB = os.environ.get('VG_LIB', '/usr/lib/voltget')
bad = 0
def check(ok, what):
    global bad
    print(('ok   ' if ok else 'FAIL ') + what, flush=True); bad += not ok
def manifest(b): return json.load(open(f'{PLACES[b]}/{NAME}.json'))
def extension_id():
    # Chromium's id of an unpacked extension with a "key": the first 16 bytes of the key's SHA-256, in letters a-p.
    import base64, hashlib
    k = json.load(open(f'{LIB}/extension/manifest.json'))['key']
    return ''.join(chr(97 + int(c, 16)) for c in hashlib.sha256(base64.b64decode(k)).hexdigest()[:32])
class Host:
    def __init__(self, args, path=None):
        self.p = subprocess.Popen([path or f'{LIB}/voltget-nm-host', *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, cwd='/')
    def send(self, obj):
        b = obj if isinstance(obj, bytes) else json.dumps(obj).encode()
        self.p.stdin.write(struct.pack('=I', len(b)) + b); self.p.stdin.flush()
    def recv(self):
        h = self.p.stdout.read(4)
        return json.loads(self.p.stdout.read(struct.unpack('=I', h)[0])) if len(h) == 4 else None
    def ask(self, body, auth=None, launch=False):
        e = {'v': 1, 'id': uuid.uuid4().hex[:8], 'body': body}
        if auth: e['auth'] = auth
        if launch: e['launch'] = True
        self.send(e); r = self.recv()
        return r and r['body']
    def close(self):
        self.p.stdin.close()
        try: return self.p.wait(10)
        except subprocess.TimeoutExpired: self.p.kill(); return 'did not end'
def browser_start(b='chromium'):
    m = manifest(b)
    return Host([f'{PLACES[b]}/{NAME}.json', 'voltget@voltget.app'] if b == 'firefox' else [m['allowed_origins'][0]], m['path'])
def client(inst): return {'browser': 'other_chromium', 'browser_version': '1.0', 'extension_version': '1.0.0', 'install_id': inst}

cmd = sys.argv[1]
if cmd in ('register', 'unregister'):
    r = subprocess.run([f'{LIB}/voltget-nm-host', '--' + cmd, sys.argv[2]], capture_output=True, text=True)
    print(r.stdout + r.stderr, end=''); check(r.returncode == 0, f'{cmd} exits 0')
    for b in sys.argv[2].split(','):
        f = f'{PLACES[b]}/{NAME}.json'
        if cmd == 'unregister': check(not os.path.lexists(f), f'{b}: nothing left at {f}'); continue
        m = manifest(b); check(m['name'] == NAME and m['type'] == 'stdio', f'{b}: manifest at {f}')
        check(m['path'] == f'{LIB}/voltget-nm-host' and os.access(m['path'], os.X_OK), f'{b}: names {m["path"]}')
        if b == 'firefox': check(m.get('allowed_extensions') == ['voltget@voltget.app'] and 'allowed_origins' not in m, 'firefox: its extension id only')
        else: check(m.get('allowed_origins') == [f'chrome-extension://{extension_id()}/'], f'{b}: allows the packaged extension only ({extension_id()})')
        st = os.stat(f); check(st.st_uid == os.getuid() and not st.st_mode & (stat.S_IWGRP | stat.S_IWOTH), f'{b}: the manifest is this user\'s and nobody else can write it')
elif cmd == 'refuse':
    for who, args in [('another extension', ['chrome-extension://abcdefghijklmnopabcdefghijklmnop/']), ('another Firefox add-on', ['/x.json', 'other@example.com']), ('no caller', [])]:
        h = Host(args); r = h.recv(); check(bool(r) and r['body'].get('data', {}).get('code') == 'forbidden' and h.close() == 2, f'{who} is refused')
    me = [f'chrome-extension://{extension_id()}/']
    h = Host(me); h.p.stdin.write(struct.pack('=I', 64 * 1024 * 1024)); h.p.stdin.flush(); check(h.recv() is None and h.p.wait(10) == 1, 'a frame said to be 64 MiB ends the host')
    h = Host(me); r = h.ask({'type': 'exec', 'data': {'cmd': 'id'}}); check(bool(r) and r['type'] == 'error', 'an unknown request is refused'); h.close()
    h = Host(me); r = h.ask({'type': 'status'}); check(bool(r) and r['type'] in ('unauthorized', 'app_unavailable'), f'a request without a token: {r and r["type"]}'); h.close()
elif cmd == 'pair':
    inst = str(uuid.uuid4()); h = browser_start()
    r = h.ask({'type': 'hello', 'data': {'client': client(inst)}}); check(bool(r) and r['type'] == 'hello_ok' and not r['data']['paired'], f'hello: {r}')
    r = h.ask({'type': 'pair_request', 'data': {'client': client(inst)}}); check(bool(r) and r['type'] == 'pair_pending', f'pairing asked for: {r and r["type"]}')
    pid, until = r['data']['pairing_id'], time.time() + float(os.environ.get('PAIR_SECONDS', '60')); print('code', r['data']['code'], flush=True)
    while time.time() < until:
        r = h.ask({'type': 'pair_poll', 'data': {'install_id': inst, 'pairing_id': pid}})
        if not r or r['type'] != 'pair_pending': break
        time.sleep(1)
    check(bool(r) and r['type'] == 'paired', f'pairing: {r and r["type"]}')
    if r and r['type'] == 'paired':
        fd = os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600); os.write(fd, json.dumps({'install_id': inst, 'token': r['data']['token']}).encode()); os.close(fd)
        r = h.ask({'type': 'status'}, auth={'install_id': inst, 'token': r['data']['token'][::-1]}); check(bool(r) and r['type'] == 'unauthorized', 'a wrong token is refused')
    check(h.close() == 0, 'the host ends when the browser closes it')
elif cmd == 'handoff':
    auth = json.load(open(sys.argv[2])); url = sys.argv[3]; h = browser_start(); hid = str(uuid.uuid4())
    from urllib.parse import urlsplit
    ck = [{'name': 'session', 'value': 'from-the-browser', 'domain': urlsplit(url).hostname, 'path': '/', 'secure': False, 'host_only': True}]
    body = {'type': 'handoff', 'data': {'handoff_id': hid, 'url': url, 'private': False, 'cookies': ck if '--cookie' in sys.argv else [], 'referrer': None, 'file_name': None}}
    r = h.ask(body, auth=auth); print(r); check(bool(r) and r['type'] == 'handoff_accepted', f'handed over: {r and r["type"]}')
    r2 = h.ask(body, auth=auth); check(bool(r2) and r and r2.get('data', {}).get('download_id') == r.get('data', {}).get('download_id'), 'the same handoff sent twice makes one download')
    r = h.ask({'type': 'handoff_release', 'data': {'handoff_id': hid}}, auth=auth); print(r); h.close()
elif cmd == 'media':
    auth = json.load(open(sys.argv[2])); h = browser_start()
    seen = [{'url': sys.argv[5], 'kind': sys.argv[4]}] if len(sys.argv) > 5 else []
    r = h.ask({'type': 'media_analyze', 'data': {'page_url': sys.argv[3], 'candidates': seen, 'cookies': [], 'private': False}}, auth=auth)
    check(bool(r) and r['type'] == 'media_analysis', f'analysed: {r and r["type"]}')
    if not r or r['type'] != 'media_analysis': print(json.dumps(r)[:600]); sys.exit(1)
    a = r['data']['analysis']; print(json.dumps(a)[:int(os.environ.get('SHOW', '1500'))])
    def options(v):
        if isinstance(v, dict):
            if 'option_id' in v or ('id' in v and 'height' in json.dumps(v)): yield v
            for x in v.values(): yield from options(x)
        elif isinstance(v, list):
            for x in v: yield from options(x)
    pick = os.environ.get('OPTION') or next((o.get('option_id') or o['id'] for o in options(a)), None); print('choice', pick)
    r = h.ask({'type': 'media_download', 'data': {'analysis_id': a.get('analysis_id') or a.get('id'), 'option_id': pick, 'confirm': False, 'private': False}}, auth=auth)
    print(r); check(bool(r) and r['type'] == 'media_queued', f'asked for: {r and r["type"]}'); h.close()
else: sys.exit(__doc__)
sys.exit(1 if bad else 0)
