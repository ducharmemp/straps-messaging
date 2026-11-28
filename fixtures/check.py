import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parent
VECTOR = json.loads((ROOT / 'known-answer.json').read_text(encoding='utf-8'))
RUST = ROOT / '../rust/target/debug/examples/interop'
JVM = ROOT / '../jvm/build/install/straps-message-jvm/bin/straps-message-jvm'


def invoke(codec, action, fields):
    return subprocess.run([codec, action], input=json.dumps(fields).encode(), capture_output=True, timeout=20)


def check(label, passed):
    if passed == (label == os.environ.get('STRAPS_PROTOCOL_INVERT')):
        raise SystemExit(f'assertion failed: {label}')
    print(label)


def check_decode(label, codec, fields, expected):
    result = invoke(codec, 'decode', fields)
    check(label, result.returncode == 0 and json.loads(result.stdout) == expected)


def main():
    known = {k: VECTOR[k] for k in ('key', 'context', 'envelope')}
    for name, codec in [('rust', RUST), ('jvm', JVM)]:
        check_decode(f'known-{name}', codec, known, VECTOR['payload'])
    for source_name, source, target_name, target in [('rust', RUST, 'jvm', JVM), ('jvm', JVM, 'rust', RUST)]:
        for direction, route in [('editor-to-app', '33'), ('app-to-editor', '44')]:
            prefix = f'{source_name}-{target_name}-{direction}'
            context = dict(VECTOR['context'], direction=direction, route=route * 16)
            fields = {'context': context, 'key': VECTOR['key']}
            payload = {'text': 'Unicode: ☃\nQuote: "', 'reply_to': '55' * 16}
            encoded = invoke(source, 'encode', dict(fields, payload=payload))
            check(f'{prefix}-encode', encoded.returncode == 0 and bool(encoded.stdout.strip()))
            envelope = encoded.stdout.decode('ascii').strip()
            check_decode(f'{prefix}-decode', target, dict(fields, envelope=envelope), payload)
            for field in context:
                changed = dict(context)
                if field == 'direction':
                    changed[field] = 'app-to-editor' if direction == 'editor-to-app' else 'editor-to-app'
                else:
                    changed[field] = '66' * 16
                result = invoke(target, 'decode', dict(fields, envelope=envelope, context=changed))
                check(f'{prefix}-wrong-{field}', result.returncode != 0 and not result.stdout)
            segments = envelope.split('.')
            segments[4] = ('A' if segments[4][0] != 'A' else 'B') + segments[4][1:]
            result = invoke(target, 'decode', dict(fields, envelope='.'.join(segments)))
            check(f'{prefix}-tag', result.returncode != 0 and not result.stdout)


if __name__ == '__main__':
    if sys.argv[1:] == ['--counterfactuals']:
        baseline = subprocess.check_output([sys.executable, __file__], text=True, timeout=90)
        for label in baseline.splitlines():
            result = subprocess.run([sys.executable, __file__], env={**os.environ, 'STRAPS_PROTOCOL_INVERT': label},
                                    capture_output=True, text=True, timeout=90)
            if result.returncode != 1 or result.stderr.strip() != f'assertion failed: {label}':
                raise SystemExit(f'counterfactual failed to detect: {label}\n{result.stderr}')
        print(f'{len(baseline.splitlines())} counterfactual assertions failed as expected')
    else:
        main()
