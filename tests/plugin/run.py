import os
import pathlib
import re
import subprocess
import tempfile

script = pathlib.Path(__file__).resolve().parent / 'test.lua'
command = ['nvim', '--headless', '-u', 'NONE', '-l', str(script)]


def run(extra):
    with tempfile.TemporaryDirectory() as state_home:
        env = {**os.environ, 'XDG_STATE_HOME': state_home, **extra}
        return subprocess.run(command, env=env, capture_output=True, text=True, timeout=60)


result = run({})
print(result.stdout + result.stderr, end='')
if result.returncode:
    raise SystemExit(result.returncode)
count = int(re.search(r'MESSENGER_ASSERTIONS=(\d+)', result.stdout + result.stderr)[1])
for assertion in range(1, count + 1):
    result = run({'MESSENGER_INVERT': str(assertion)})
    if result.returncode == 0 or f'assertion {assertion}:' not in result.stdout + result.stderr:
        print(result.stdout + result.stderr)
        raise SystemExit(f'counterfactual {assertion} did not fail at its assertion')
print(f'All {count} inverted assertions failed at the intended assertion.')
