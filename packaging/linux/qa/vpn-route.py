#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""vpn-route.py <folder with route_fetch and voltget-cli> <result.json> [--expect-leaks]

Which way VoltGet's downloads leave a computer while a VPN is up (A-01). As root, in the throwaway test machine only: it
changes routes and rules. The programs run as the user who called sudo.

"This computer" and "the Internet" are two network namespaces, each with one of two network cards of the machine that hang
on a cable of their own (README.md has the options for QEMU), so nothing can leave the machine. The download server is
reached through the card or through the tunnel, and writes down the address it was called from; packets for it that came
over the card outside the tunnel are counted as well. The tunnels are a real WireGuard device and a TUN device, with the routes
and rules wg-quick, NetworkManager and OpenVPN put in place (their programs are not needed).
"""
import ctypes, fcntl, hashlib, http.server, json, os, select, socket, struct, subprocess, sys, threading, time

PC, NS, ORIGIN, SERVER, CARD, GATEWAY = 'pc', 'net', '198.51.100.10', '203.0.113.1', 'enp0s2', '10.0.2.2'
CARDS = '52:54:00:aa:00:01', '52:54:00:aa:00:02'  # this computer's, the Internet's
ME, PEER, PORT, MARK, SIZE = '10.66.0.2', '10.66.0.1', 8080, 51820, 3_000_000
TMP = '/run/vpn-route'
BODY = hashlib.shake_256(b'voltget').digest(SIZE)


def sh(cmd, ok=False):
    r = subprocess.run(cmd, shell=True, capture_output=True, text=True)
    if r.returncode and not ok:
        raise SystemExit(f'{cmd}\n{r.stdout}{r.stderr}')
    return r.stdout


# ---- the server, inside the namespace ----------------------------------------------------------------------------------
class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *a):
        pass

    def do_HEAD(self):
        self.answer(False)

    def do_GET(self):
        self.answer(True)

    def answer(self, body):
        with open(f'{TMP}/calls', 'a') as f:
            f.write(json.dumps({'from': self.client_address[0], 'path': self.path, 't': time.time()}) + '\n')
        a, b, r = 0, SIZE - 1, self.headers.get('Range', '')
        if r.startswith('bytes='):
            x, y = r[6:].split(',')[0].split('-')
            a, b = (int(x), min(int(y or b), b)) if x else (SIZE - int(y), b)
        self.send_response(206 if r else 200)
        self.send_header('Accept-Ranges', 'bytes')
        self.send_header('ETag', '"one"')
        self.send_header('Content-Length', str(b - a + 1))
        if r:
            self.send_header('Content-Range', f'bytes {a}-{b}/{SIZE}')
        self.end_headers()
        while body and a <= b:
            n = min(16384, b - a + 1)
            self.wfile.write(BODY[a:a + n])
            a += n
            if '/slow' in self.path:
                time.sleep(1)


def serve():
    count = {'outside': 0, 'tunnel': 0, 'other': 0}

    def watch():
        s = socket.socket(socket.AF_PACKET, socket.SOCK_DGRAM, socket.htons(3))
        s.bind(('wan', 3))
        last = 0
        while True:
            if select.select([s], [], [], 0.2)[0]:
                p, (_, protocol, direction, *_) = s.recvfrom(65535)
                if protocol == 0x0800:
                    ends = {socket.inet_ntoa(p[12:16]), socket.inet_ntoa(p[16:20])}
                    count['outside'] += ORIGIN in ends
                    count['tunnel'] += SERVER in ends
                    count['other'] += direction != 4 and not ends & {ORIGIN, SERVER, GATEWAY}
                elif protocol == 0x86DD:
                    count['other'] += direction != 4 and p[6] not in (0, 58)  # not the neighbours' own talk
            if time.time() - last > 0.2:
                last = time.time()
                with open(f'{TMP}/count.new', 'w') as f:
                    json.dump(count, f)
                os.rename(f'{TMP}/count.new', f'{TMP}/count')

    threading.Thread(target=watch, daemon=True).start()
    srv = http.server.ThreadingHTTPServer(('0.0.0.0', PORT), Handler)
    srv.daemon_threads = True
    srv.serve_forever()


# ---- WireGuard over netlink (there is no `wg` in the test machine) -----------------------------------------------------
def attr(kind, data):
    return struct.pack('HH', 4 + len(data), kind) + data + b'\0' * (-len(data) % 4)


def genl(s, family, cmd, body, flags=5):
    s.send(struct.pack('IHHII', 20 + len(body), family, flags, 1, 0) + struct.pack('BBH', cmd, 1, 0) + body)
    r = s.recv(65535)
    if struct.unpack_from('H', r, 4)[0] == 2 and struct.unpack_from('i', r, 16)[0]:
        raise OSError(-struct.unpack_from('i', r, 16)[0], 'netlink')
    return r


def wg(name, private, port, mark, peer, endpoint, allowed):
    s = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 16)
    s.bind((0, 0))
    r, at, family = genl(s, 16, 3, attr(2, b'wireguard\0'), 1), 20, None
    while at + 4 <= len(r):
        n, k = struct.unpack_from('HH', r, at)
        if k == 1:
            family = struct.unpack_from('H', r, at + 4)[0]
        at += max(4, (n + 3) & ~3)
    ips = b''
    for net in allowed:
        ip, bits = net.split('/')
        ips += attr(0x8000, attr(1, struct.pack('H', socket.AF_INET)) + attr(2, socket.inet_aton(ip)) + attr(3, bytes([int(bits)])))
    p = attr(1, peer) + attr(3, struct.pack('I', 2)) + attr(0x8009, ips)
    if endpoint:
        p += attr(4, struct.pack('!2sH4s8x', struct.pack('H', socket.AF_INET), endpoint[1], socket.inet_aton(endpoint[0]))) + attr(5, struct.pack('H', 5))
    genl(s, family, 1, attr(2, name.encode() + b'\0') + attr(3, private) + attr(6, struct.pack('H', port)) + attr(7, struct.pack('I', mark)) + attr(0x8008, attr(0x8000, p)))


def key():
    der = subprocess.run(['openssl', 'genpkey', '-algorithm', 'X25519', '-outform', 'DER'], capture_output=True, check=True).stdout
    pub = subprocess.run(['openssl', 'pkey', '-inform', 'DER', '-pubout', '-outform', 'DER'], input=der, capture_output=True, check=True).stdout
    return der[-32:], pub[-32:]


# ---- a TUN device with this program as the VPN's client and server -----------------------------------------------------
LIBC = ctypes.CDLL(None, use_errno=True)


def tun(name, ns=None):
    here = os.open('/proc/self/ns/net', os.O_RDONLY)
    if ns:
        LIBC.setns(os.open(f'/run/netns/{ns}', os.O_RDONLY), 0x40000000)
    fd = os.open('/dev/net/tun', os.O_RDWR)
    fcntl.ioctl(fd, 0x400454CA, struct.pack('16sH22x', name.encode(), 0x1001))
    LIBC.setns(here, 0x40000000)
    return fd


def pump(a, b, stop):
    while not stop.is_set():
        for fd in select.select([a, b], [], [], 0.2)[0]:
            try:
                os.write(b if fd == a else a, os.read(fd, 65535))
            except OSError:
                pass


class Tun:
    def __enter__(self):
        self.stop, self.fds = threading.Event(), (tun('tun0'), tun('tuns', NS))
        self.t = threading.Thread(target=pump, args=(*self.fds, self.stop), daemon=True)
        self.t.start()
        sh(f'ip netns exec {NS} ip addr add {PEER}/24 dev tuns; ip netns exec {NS} ip link set tuns up; ip addr add {ME}/24 dev tun0; ip link set tun0 up')

    def __exit__(self, *a):
        self.stop.set()
        self.t.join()
        for fd in self.fds:
            os.close(fd)


class Wg:
    def __init__(self, allowed=('0.0.0.0/0',), address=True, mark=0):
        self.allowed, self.address, self.mark = allowed, address, mark

    def __enter__(self):
        (mine, my_pub), (theirs, their_pub) = key(), key()
        sh('ip link add wg0 type wireguard')
        sh(f'ip netns exec {NS} ip link add wgs type wireguard')
        wg('wg0', mine, 0, self.mark, their_pub, (SERVER, 51820), self.allowed)
        here = os.open('/proc/self/ns/net', os.O_RDONLY)
        LIBC.setns(os.open(f'/run/netns/{NS}', os.O_RDONLY), 0x40000000)
        try:
            wg('wgs', theirs, 51820, 0, my_pub, None, [f'{ME}/32'])
        finally:
            LIBC.setns(here, 0x40000000)
        sh(f'ip netns exec {NS} ip addr add {PEER}/24 dev wgs; ip netns exec {NS} ip link set wgs mtu 1420 up')
        if self.address:
            sh(f'ip addr add {ME}/32 dev wg0')
        sh('ip link set wg0 mtu 1420 up')

    def __exit__(self, *a):
        sh(f'ip link del wg0; ip netns exec {NS} ip link del wgs', ok=True)


class Routes:
    """Routes and rules put in place for a while."""

    def __init__(self, *cmds):
        self.cmds = cmds

    def __enter__(self):
        for c in self.cmds:
            sh('ip ' + c)

    def __exit__(self, *a):
        for c in reversed(self.cmds):
            sh('ip ' + c.replace(' add ', ' del ', 1), ok=True)


class Away(Routes):
    """The same, while the card has no way out of its own (Wi-Fi out of reach, a router that is off)."""

    def __enter__(self):
        super().__enter__()
        self.was = [(v, r) for v in ('-4', '-6') for r in sh(f'ip {v} route show default').splitlines() if f'dev {CARD}' in r]
        for v, r in self.was:
            sh(f'ip {v} route del {r}', ok=v == '-6')

    def __exit__(self, *a):
        for v, r in self.was:
            sh(f'ip {v} route add {r}', ok=v == '-6')
        super().__exit__(*a)


TO_SERVER = f'route add {SERVER}/32 via {GATEWAY} dev {CARD}'
HALVES = lambda dev: (TO_SERVER, f'route add 0.0.0.0/1 dev {dev}', f'route add 128.0.0.0/1 dev {dev}')
REPLACED = 'route add default dev tun0 metric 50'  # NetworkManager's for a VPN
WG_QUICK = (f'route add 0.0.0.0/0 dev wg0 table {MARK}', f'rule add not fwmark {MARK} table {MARK}', 'rule add table main suppress_prefixlength 0')


# ---- the network ---------------------------------------------------------------------------------------------------------
def network():
    """This computer and the Internet, each a network namespace with one of the test machine's two spare cards."""
    os.makedirs(TMP, exist_ok=True)
    os.chmod(TMP, 0o755)
    for m in ('wireguard', 'tun'):
        sh(f'modprobe {m}', ok=True)
    cards = {open(f'/sys/class/net/{n}/address').read().strip(): n for n in os.listdir('/sys/class/net')}
    for ns, mac, name, addresses in ((PC, CARDS[0], CARD, ('10.0.2.15/24', '2001:db8:2::15/64')), (NS, CARDS[1], 'wan', (f'{GATEWAY}/24', '2001:db8:2::2/64'))):
        if mac not in cards:
            raise SystemExit(f'no network card {mac}: start the test machine with the two cards of packaging/linux/qa/README.md')
        sh(f'ip netns add {ns}; ip link set {cards[mac]} down; ip link set {cards[mac]} netns {ns}; ip -n {ns} link set {cards[mac]} name {name}; ip -n {ns} link set lo up')
        # what Ubuntu sets on a computer (2), and a router that takes any packet (0)
        sh(f'ip netns exec {ns} sysctl -qw net.ipv4.conf.all.rp_filter={2 * (ns == PC)} net.ipv4.conf.default.rp_filter={2 * (ns == PC)} net.ipv4.conf.{name}.rp_filter={2 * (ns == PC)} net.ipv4.conf.all.src_valid_mark=1')
        for a in addresses:
            sh(f'ip -n {ns} addr add {a} dev {name}' + ' nodad' * (':' in a))
        sh(f'ip -n {ns} link set {name} up')
    # metric 100, as NetworkManager gives a wired card: without one the card's route would win over any VPN's
    sh(f'ip -n {PC} route add default via {GATEWAY} dev {CARD} metric 100; ip -n {PC} -6 route add default via 2001:db8:2::2 dev {CARD}')
    sh(f'ip -n {NS} addr add {ORIGIN}/32 dev lo; ip -n {NS} addr add {SERVER}/32 dev lo')


def others():
    """Packets for anyone else that this computer's card sent (nobody answers them)."""
    return json.load(open(f'{TMP}/count'))['other']


# ---- the programs --------------------------------------------------------------------------------------------------------
class Fetch:
    def __init__(self, bin, folder, seconds=40):
        sh(f'mkdir -p {folder}; chown {USER} {folder}')
        self.p = subprocess.Popen(['sudo', '-u', USER, 'env', f'ROUTE_FETCH_SECONDS={seconds}', f'{bin}/route_fetch', folder], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(f'{folder}.err', 'w'), text=True)
        assert self.until('READY')

    def until(self, word):
        for line in self.p.stdout:
            if line.startswith(word):
                return line.strip()
        raise SystemExit('route_fetch ended')

    def say(self, line):
        self.p.stdin.write(line + '\n')
        self.p.stdin.flush()

    def get(self, what):
        self.say(what)
        return self.until('RESULT')

    def end(self):
        self.p.stdin.close()
        self.p.wait(30)


def torrent(name):
    n, pieces = 65536, b''
    for i in range(0, SIZE, n):
        pieces += hashlib.sha1(BODY[i:i + n]).digest()
    e = lambda b: str(len(b)).encode() + b':' + b
    info = b'd6:lengthi%de4:name%s12:piece lengthi%de6:pieces%se' % (SIZE, e(name.encode()), n, e(pieces))
    path = f'{TMP}/{name}.torrent'
    with open(path, 'wb') as f:
        f.write(b'd4:info%s8:url-list%se' % (info, e(f'http://{ORIGIN}:{PORT}/{name}'.encode())))
    return path


ROWS, EXPECT_LEAKS = [], '--expect-leaks' in sys.argv


def seen(path):
    who = {c['from'] for c in map(json.loads, open(f'{TMP}/calls')) if c['path'] == '/' + path} if os.path.exists(f'{TMP}/calls') else set()
    return '+'.join(sorted('card' if w.startswith('10.0.2.') else 'vpn' if w == ME else w for w in who)) or 'nobody'


def outside():
    time.sleep(0.6)
    return json.load(open(f'{TMP}/count'))['outside']


def check(case, by, path, want, act, done=None, says=''):
    """`act` runs one download of `path`; the server must have been called from `want` only, and the program say `says`."""
    before, other = outside(), others()
    said = act()
    got, plain, other = seen(path), outside() - before, others() - other
    leak = want != 'card' and (plain > 0 or 'card' in got)
    ok = got == want and not leak and (done is None or done == ('Completed' in said)) and says in said
    ROWS.append(dict(case=case, by=by, want=want, server_saw=got, outside_packets=plain, other_card_packets=other, ok=ok, leak=leak, said=said))
    print(f"{'ok  ' if ok else 'LEAK' if leak else 'BAD '} {case:34} {by:8} wanted {want:6} server saw {got:8} packets outside {plain:5} other {other:3}  {said[:150]}", flush=True)


def all_three(bin, case, want, setup, says=''):
    tag = case.split(':')[0].replace(' ', '-')
    with setup[0], setup[1]:
        done = want != 'nobody'
        f = Fetch(bin, f'{TMP}/{tag}', 40 if done else 15)
        url = lambda n: f'http://{ORIGIN}:{PORT}/{n}'
        check(case, 'app', f'{tag}-a', want, lambda: f.get(url(f'{tag}-a')), done, says)
        check(case, 'torrent', f'{tag}-t', want, lambda: f.get(torrent(f'{tag}-t')), done)
        f.end()
        out = f'{TMP}/{tag}-cli'

        def cli():
            sh(f'mkdir -p {out}; chown {USER} {out}')
            r = subprocess.run(['sudo', '-u', USER, 'timeout', '40' if done else '15', f'{bin}/voltget-cli', 'get', url(f'{tag}-c'), '-o', f'{out}/c.bin'], capture_output=True, text=True)
            same = os.path.exists(f'{out}/c.bin') and open(f'{out}/c.bin', 'rb').read() == BODY
            return ('Completed ' if same else 'not completed ') + ' '.join((r.stdout + r.stderr).split())[-140:]

        check(case, 'cli', f'{tag}-c', want, cli, done, says)


class Nothing:
    def __enter__(self):
        pass

    def __exit__(self, *a):
        pass


def main():
    global USER
    bin, result, USER = sys.argv[1], sys.argv[2], os.environ.get('SUDO_USER', 'vg')
    server = subprocess.Popen(['ip', 'netns', 'exec', NS, sys.executable, os.path.abspath(__file__), '--serve'])
    time.sleep(2)
    url = lambda n: f'http://{ORIGIN}:{PORT}/{n}'
    try:
        # A check of the check: the server is reached both ways, and each is told apart.
        def curl(n):
            r = subprocess.run(['curl', '-s', '-m', '20', '-o', '/dev/null', '-w', '%{http_code} %{size_download}', url(n)], capture_output=True, text=True).stdout
            return ('Completed ' if r == f'200 {SIZE}' else 'not completed ') + r
        check('the check itself, no VPN', 'curl', 'self-card', 'card', lambda: curl('self-card'), True)
        with Wg(mark=MARK), Routes(*WG_QUICK):
            check('the check itself, WireGuard', 'curl', 'self-wg', 'vpn', lambda: curl('self-wg'), True)
        with Tun(), Routes(*HALVES('tun0')):
            check('the check itself, TUN', 'curl', 'self-tun', 'vpn', lambda: curl('self-tun'), True)
        with Tun(), Routes(REPLACED):
            check('the check itself, route replaced', 'curl', 'self-default', 'vpn', lambda: curl('self-default'), True)

        all_three(bin, 'none: no VPN', 'card', (Nothing(), Nothing()))
        all_three(bin, 'wgquick: wg-quick, all traffic', 'vpn', (Wg(mark=MARK), Routes(*WG_QUICK)))
        all_three(bin, 'wghalves: WireGuard, two halves', 'vpn', (Wg(('0.0.0.0/1', '128.0.0.0/1')), Routes(*HALVES('wg0'))))
        all_three(bin, 'ovpn: OpenVPN def1', 'vpn', (Tun(), Routes(*HALVES('tun0'))))
        all_three(bin, 'default: the default route replaced', 'vpn', (Tun(), Routes(REPLACED)))
        all_three(bin, 'split: only an office network', 'card', (Wg(('192.0.2.0/24',)), Routes('route add 192.0.2.0/24 dev wg0')))
        all_three(bin, 'noaddress: a tunnel without address', 'nobody', (Wg(address=False), Routes(*HALVES('wg0'))))
        all_three(bin, 'closed: VPN up, Internet closed', 'nobody', (Wg(('192.0.2.0/24',), mark=MARK), Routes(f'route add unreachable default table {MARK}', *WG_QUICK[1:])))
        # No network, and a tunnel that carries something else: the download waits for an adapter; it is not tried over the tunnel.
        all_three(bin, 'away: no network, an idle tunnel', 'nobody', (Wg(('192.0.2.0/24',)), Away('route add 192.0.2.0/24 dev wg0')), 'no usable')

        # A VoltGet that was running before: the VPN connects, is unticked, ticked again, and goes away.
        f = Fetch(bin, f'{TMP}/live', 120)
        check('live 1: before the VPN', 'app', 'live-1', 'card', lambda: f.get(url('live-1')), True)
        with Wg(mark=MARK), Routes(*WG_QUICK):
            check('live 2: just after it connected', 'app', 'live-2', 'vpn', lambda: f.get(url('live-2')), True)
            check('live 3: a torrent added then', 'torrent', 'live-3', 'vpn', lambda: f.get(torrent('live-3')), True)
            f.say('exclude wg0')
            f.until('EXCLUDED')
            check('live 4: the VPN unticked', 'app', 'live-4', 'card', lambda: f.get(url('live-4')), True)
            f.say('exclude')
            f.until('EXCLUDED')
            check('live 5: ticked again', 'app', 'live-5', 'vpn', lambda: f.get(url('live-5')), True)
        check('live 6: the VPN is gone', 'app', 'live-6', 'card', lambda: f.get(url('live-6')), True)

        # A download that runs while the VPN connects moves into it: nothing goes over the card 6 s later, and the file is whole.
        f.say(url('slow'))
        time.sleep(5)
        with Wg(mark=MARK), Routes(*WG_QUICK):
            up = time.time()
            time.sleep(6)
            before = outside()
            said = f.until('RESULT')
            plain, late = outside() - before, sorted({c['from'] for c in map(json.loads, open(f'{TMP}/calls')) if c['path'] == '/slow' and c['t'] > up + 6})
            leak, ok = plain > 0, plain == 0 and seen('slow') == 'card+vpn' and 'Completed' in said
            ROWS.append(dict(case='live 7: running when it connected', by='app', want='vpn', server_saw=seen('slow'), late_calls=late, outside_packets=plain, ok=ok, leak=leak, said=said))
            print(f"{'ok  ' if ok else 'LEAK' if leak else 'BAD '} live 7: running when it connected   app      server saw {seen('slow')}, from 6 s after it {late or 'nobody new'}, packets outside {plain}  {said[:150]}", flush=True)
        f.end()
    finally:
        server.terminate()
        with open(result, 'w') as o:
            json.dump(ROWS, o, indent=1)
    own = [r for r in ROWS if r['by'] == 'curl']
    leaks, bad = [r for r in ROWS if r['leak']], [r for r in ROWS if not r['ok']]
    print(f'{len(ROWS)} rows, {len(leaks)} leaks, {len(bad) - len(leaks)} other failures')
    if EXPECT_LEAKS:
        sys.exit(0 if leaks and all(r['ok'] for r in own) else 1)
    sys.exit(1 if bad else 0)


if __name__ == '__main__':
    if sys.argv[1:] == ['--serve']:
        serve()
    elif os.environ.get('VPN_ROUTE_INSIDE'):
        main()
    else:
        network()
        os.execvpe('ip', ['ip', 'netns', 'exec', PC, sys.executable, os.path.abspath(__file__), *sys.argv[1:]], {**os.environ, 'VPN_ROUTE_INSIDE': '1'})
