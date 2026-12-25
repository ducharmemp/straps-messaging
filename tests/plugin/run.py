import os
import pathlib
import re
import subprocess
import tempfile


def run(script, invert=None):
    with tempfile.TemporaryDirectory() as home:
        env = dict(os.environ, XDG_STATE_HOME=home, XDG_DATA_HOME=home)
        env['MESSENGER_INVERT'] = '' if invert is None else str(invert)
        command = ['nvim', '--headless', '-u', 'NONE', '-l', str(script)]
        return subprocess.run(command, env=env, capture_output=True, text=True, timeout=180)


for name in ('test.lua', 'agent_messages.lua', 'inbound_sessions.lua', 'session_sync.lua'):
    script = pathlib.Path(__file__).resolve().with_name(name)
    result = run(script)
    print(name, result.stdout + result.stderr, end='', flush=True)
    if result.returncode:
        raise SystemExit(result.returncode)
    count = int(re.search(r'MESSENGER_ASSERTIONS=(\d+)', result.stdout + result.stderr)[1])
    for assertion in range(1, count + 1):
        result = run(script, assertion)
        if result.returncode == 0 or f'assertion {assertion}:' not in result.stdout + result.stderr:
            print(result.stdout + result.stderr)
            raise SystemExit(f'{name} counterfactual {assertion} did not fail at its assertion')
    print(f'All {count} inverted assertions failed at the intended assertion.', flush=True)
