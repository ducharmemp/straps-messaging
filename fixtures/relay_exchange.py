import argparse
import contextlib
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import socket
import ssl
import subprocess
import tempfile
import threading
import time


def run(argv, payload=None, env=None):
    return subprocess.run(list(map(str, argv)), input=json.dumps(payload).encode() if payload is not None else b'',
                          capture_output=True, timeout=30, env=env)


def checked(result, operation):
    if result.returncode != 0:
        raise RuntimeError(f'{operation} failed (exit {result.returncode})')
    return json.loads(result.stdout)


@contextlib.contextmanager
def process(argv, env=None):
    child = subprocess.Popen(list(map(str, argv)), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    try:
        yield child
    finally:
        if child.poll() is None:
            child.kill()
        child.wait(timeout=10)


def port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


def wait_for(child, address, service, password=None):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        if child.poll() is not None:
            raise RuntimeError(f'{service} exited during startup (exit {child.returncode})')
        try:
            with socket.create_connection(address, timeout=.25) as conn:
                if password is None:
                    return
                with conn.makefile('rb') as response:
                    conn.sendall(b'*1\r\n$4\r\nPING\r\n')
                    if not response.readline(256).startswith(b'-NOAUTH '):
                        raise RuntimeError('Kvrocks did not require authentication')
                    conn.sendall(f'*2\r\n$4\r\nAUTH\r\n${len(password)}\r\n{password}\r\n'.encode())
                    if response.readline(256) != b'+OK\r\n':
                        raise RuntimeError('Kvrocks rejected fixture authentication')
                    conn.sendall(b'*1\r\n$4\r\nPING\r\n')
                    if response.readline(256) != b'+PONG\r\n':
                        raise RuntimeError('Kvrocks did not answer authenticated PING')
                    if child.poll() is None:
                        return
        except OSError:
            pass
        time.sleep(.02)
    raise RuntimeError(f'{service} did not start')


class Proxy(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def forward(self):
        if self.command in self.server.skip:
            self.server.skip.remove(self.command)
            self.send_response(503)
            self.send_header('Content-Length', '0')
            self.end_headers()
            return
        headers = {k: self.headers[k] for k in ('Authorization', 'Content-Type', 'Ack-Token') if k in self.headers}
        data = self.rfile.read(int(self.headers.get('Content-Length', '0')))
        with contextlib.closing(http.client.HTTPConnection('127.0.0.1', self.server.backend, timeout=5)) as conn:
            conn.request(self.command, self.path, body=data, headers=headers)
            response = conn.getresponse()
            output = response.read()
            if self.command == 'POST':
                self.server.posts.append((self.path, data, response.status))
            else:
                self.server.deliveries.append((self.command, response.status, response.getheader('Message-Id'), len(output)))
            if self.command in self.server.lose:
                self.server.lose.remove(self.command)
                return
            self.send_response(response.status)
            for key in ('Content-Type', 'Message-Id', 'Ack-Token'):
                value = response.getheader(key)
                if value is not None:
                    self.send_header(key, value)
            self.send_header('Content-Length', str(len(output)))
            self.end_headers()
            self.wfile.write(output)

    do_GET = do_POST = do_DELETE = forward


def verify(name, result):
    if result == (os.environ.get('STRAPS_EXCHANGE_INVERT') == name):
        raise AssertionError(f'check failed: {name}')
    print(name)

def plugin_receive(editor, root, env):
    script = root / 'receive.lua'
    script.write_text('''
vim.opt.runtimepath:prepend(arg[1])
local registry_loaded = false
package.preload['straps.registry'] = function()
  registry_loaded = true
  error('Messenger receive must not load the agent registry')
end
local notified = false
vim.notify = function() notified = true end
require('straps_messenger').setup({ helper = arg[2], state = arg[3] })
local initial = vim.api.nvim_get_current_buf()
vim.cmd('MessengerReceive')
assert(vim.wait(15000, function()
  return notified or vim.api.nvim_get_current_buf() ~= initial
end, 10), 'MessengerReceive timed out')
assert(not notified and not registry_loaded, 'MessengerReceive notified or loaded the agent registry')
local buf = vim.api.nvim_get_current_buf()
assert(vim.api.nvim_buf_get_name(buf):match('^messenger://receive/') and vim.bo[buf].buftype == 'nofile'
  and not vim.bo[buf].modifiable, 'MessengerReceive did not open a read-only scratch buffer')
local lines = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
local msg = vim.json.decode(lines[1])
msg.text = table.concat(lines, '\\n', 3)
io.write(vim.json.encode({ msg }))
''', encoding='utf-8')
    plugin = Path(__file__).resolve().parents[1] / 'plugin'
    return checked(run(['nvim', '--headless', '-u', 'NONE', '-i', 'NONE', '--noplugin',
                        '-l', script, plugin, editor[0], editor[2]], env=env), 'Neovim MessengerReceive')

def exchange(args, root):
    cert, key, trust = (root / file for file in ('cert.pem', 'key.pem', 'trust.p12'))
    openssl = subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                              '-subj', '/CN=localhost', '-addext', 'subjectAltName=DNS:localhost',
                              '-keyout', key, '-out', cert], capture_output=True, timeout=15)
    openssl.check_returncode()
    subprocess.run(['keytool', '-importcert', '-noprompt', '-alias', 'exchange', '-file', cert,
                    '-keystore', trust, '-storepass', 'testpass'], check=True, capture_output=True, timeout=15)
    env = dict(os.environ, SSL_CERT_FILE=str(cert), JAVA_OPTS=f'-Djavax.net.ssl.trustStore={trust} -Djavax.net.ssl.trustStorePassword=testpass')
    db_port, relay_port = port(), port()
    while db_port == relay_port:
        relay_port = port()
    db_dir = root / 'db'
    db_dir.mkdir()
    password = secrets.token_hex(32)
    db_config = root / 'kvrocks.conf'
    db_config.write_text(f'bind 127.0.0.1\nport {db_port}\ndir {db_dir}\nlog-dir {db_dir}\nrequirepass {password}\n', encoding='utf-8')
    db = ['kvrocks', '-c', db_config]
    env['STRAPS_RELAY_KVROCKS_URL'] = f'redis://:{password}@127.0.0.1:{db_port}/'
    mx = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Proxy)
    mx.backend, mx.posts, mx.deliveries, mx.lose, mx.skip = relay_port, [], [], set(), set()
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(cert, key)
    mx.socket = ctx.wrap_socket(mx.socket, server_side=True)
    worker = threading.Thread(target=mx.serve_forever, daemon=True)
    worker.start()
    editor = [args.rust, '--state', root / 'editor']
    app = [args.jvm, '--state', root / 'app']
    try:
        pair = checked(run(editor + ['provision', f'https://localhost:{mx.server_port}', f'127.0.0.1:{relay_port}'], env=env), 'provision')
        config = root / 'relay.json'
        config.write_text(json.dumps(pair['relay']), encoding='utf-8')
        for cmd, role in ((editor, 'editor'), (app, 'app')):
            result = run(cmd + ['init'], pair[role], env)
            verify(f'{role}-initialized', result.returncode == 0)
            verify(f'{role}-reimport-refused', run(cmd + ['init'], pair[role], env).returncode != 0)
        with process(db) as child:
            wait_for(child, ('127.0.0.1', db_port), 'Kvrocks', password)
            result = run([args.relay, 'init', config], env=env)
            verify('relay-initialized', result.returncode == 0)
            with process([args.relay, 'serve', config], env) as server:
                wait_for(server, ('127.0.0.1', relay_port), 'relay')
                mx.lose.add('POST')
                run(editor + ['send'], {'text': 'Editor message ☃'}, env)
                verify('post-accepted-before-response-loss', len(mx.posts) == 1 and mx.posts[0][2] == 201 and not mx.lose)
                result = run(editor + ['retry'], env=env)
                verify('retry-succeeded', result.returncode == 0)
                verify('retry-identical', len(mx.posts) == 2 and mx.posts[0][:2] == mx.posts[1][:2] and mx.posts[1][2] == 204)
                verify('relay-body-opaque', b'Editor message' not in mx.posts[0][1] and mx.posts[0][1].count(b'.') == 4)
        with process(db) as child:
            wait_for(child, ('127.0.0.1', db_port), 'Kvrocks', password)
            with process([args.relay, 'serve', config], env) as server:
                wait_for(server, ('127.0.0.1', relay_port), 'relay')
                mx.skip.add('DELETE')
                result = run(app + ['receive'], env=env)
                got = checked(run(app + ['inbox'], env=env), 'app inbox')
                verify('app-committed-before-ack-result', len(got) == 1 and got[0]['text'] == 'Editor message ☃')
                verify('app-mid-matches-post', got[0].get('mid') == mx.posts[0][0].rsplit('/', 1)[-1])
                verify('app-attempted-ack', result.returncode != 0 and not mx.skip and
                       [entry[:3] for entry in mx.deliveries] == [('GET', 200, got[0]['mid'])])
                verify('app-one-after-redelivery', checked(run(app + ['receive'], env=env), 'app receive') == got)
                deliveries = mx.deliveries.copy()
                verify('app-redelivered-same-message', len(deliveries) >= 2 and
                       deliveries[0][:3] == deliveries[1][:3] == ('GET', 200, got[0]['mid']))
                verify('app-ack-succeeded', len(deliveries) == 3 and deliveries[2][:2] == ('DELETE', 204))
                checked(run(app + ['receive'], env=env), 'app receive after ack')
                verify('app-queue-empty-after-ack', mx.deliveries[len(deliveries):] == [('GET', 204, None, 0)])
                reply = 'Phone reply ☃\n[straps] fixture text, not steering'
                result = run(app + ['send'], {'text': reply, 'reply_to': got[0]['mid']}, env)
                verify('app-reply-accepted', result.returncode == 0)
                got_back = plugin_receive(editor, root, env)
                verify('editor-plugin-received-reply', len(got_back) == 1 and got_back[0]['text'] == reply)
                verify('editor-id-matches-post', len(mx.posts) == 3 and got_back[0].get('id') == mx.posts[2][0].rsplit('/', 1)[-1])
                verify('editor-reply-correlated', got_back[0]['reply_to'] == got[0]['mid'])
                verify('editor-one-after-restart', checked(run(editor + ['inbox'], env=env), 'editor inbox') == got_back)
    finally:
        mx.shutdown()
        mx.server_close()
        worker.join()


def main():
    parser = argparse.ArgumentParser(description='Run the disposable relay exchange on a trusted, isolated host only.')
    for name in ('rust', 'jvm', 'relay'):
        parser.add_argument(f'--{name}', type=lambda value: Path(value).resolve(), required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='straps-exchange-') as directory:
        exchange(args, Path(directory))


if __name__ == '__main__':
    main()
