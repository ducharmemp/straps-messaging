import os
import pathlib
import re
import subprocess

root = pathlib.Path(__file__).resolve().parents[3]
os.chdir(root)
command = ['nvim', '--headless', '-u', 'NONE', '-l', 'straps-message-protocol/plugin/tests/test.lua']
result = subprocess.run(command, capture_output=True, text=True, timeout=60)
print(result.stdout + result.stderr, end='')
if result.returncode:
    raise SystemExit(result.returncode)
count = int(re.search(r'MESSENGER_ASSERTIONS=(\d+)', result.stdout + result.stderr)[1])
for assertion in range(1, count + 1):
    result = subprocess.run(command, env={**os.environ, 'MESSENGER_INVERT': str(assertion)}, capture_output=True, text=True, timeout=60)
    if result.returncode == 0 or f'assertion {assertion}:' not in result.stdout + result.stderr:
        print(result.stdout + result.stderr)
        raise SystemExit(f'counterfactual {assertion} did not fail at its assertion')
print(f'All {count} inverted assertions failed at the intended assertion.')
