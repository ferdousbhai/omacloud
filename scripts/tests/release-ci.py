#!/usr/bin/env python3
"""Exercise CI artifact provenance and signing gates without keys or publication."""
import io
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[2]
SHA = 'a' * 40


def check(failure=''):
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        (root / 'scripts').mkdir()
        (root / 'bin').mkdir()
        (root / 'Cargo.toml').write_text('version = "1.2.3"\n')
        (root / 'CHANGELOG.md').write_text('## 1.2.3 (2026-10-08)\nTest release.\n')
        release_tag = 'v1.2.2' if failure in ('stale-release-tag', 'stale-release-tag-unchanged') else 'v1.2.3'
        installer, replaced = re.subn(
            r'^RELEASE_TAG=v[0-9.]+$',
            f'RELEASE_TAG={release_tag}',
            (ROOT / 'install.sh').read_text(),
            flags=re.MULTILINE,
        )
        assert replaced == 1, 'install.sh has no RELEASE_TAG=v... line'
        (root / 'install.sh').write_text(installer)
        # The README's install command names the release whose install.sh it checks: this one, or an earlier one
        # that published the same file ('pinned-same'); never one whose installer was another ('readme-pin').
        pin = '1.2.3' if failure not in ('readme-pin', 'pinned-same', 'stale-release-tag-unchanged') else '1.2.2'
        (root / 'README.md').write_text(
            f'  curl -fsSLo "$f" https://github.com/ferdousbhai/omacloud/releases/download/v{pin}/install.sh &&\n')
        script = root / 'scripts/release-ci.sh'
        script.write_text((ROOT / 'scripts/release-ci.sh').read_text())
        # Its Omarchy recipe step fails here (no recipe at the tag), which must only warn.
        (root / 'scripts/omarchy-pkgs.sh').write_text((ROOT / 'scripts/omarchy-pkgs.sh').read_text())
        for architecture in ('x86_64', 'aarch64'):
            artifact = root / architecture
            artifact.mkdir()
            (artifact / 'source-commit.txt').write_text(('b' * 40 if failure == 'manifest' else SHA) + '\n')
            metadata = f'pkgname = omacloud\npkgver = 1.2.3-1\narch = {architecture}\n'
            if failure == 'metadata' and architecture == 'aarch64':
                metadata = metadata.replace('arch = aarch64', 'arch = x86_64')
            with tarfile.open(artifact / f'omacloud-1.2.3-1-{architecture}.pkg.tar.zst', 'w') as archive:
                entry = tarfile.TarInfo('.PKGINFO')
                entry.size = len(metadata.encode())
                archive.addfile(entry, io.BytesIO(metadata.encode()))
        for number, architecture in enumerate(('x86_64', 'aarch64'), 1):
            with zipfile.ZipFile(root / f'artifact-{number}.zip', 'w') as archive:
                for path in (root / architecture).iterdir():
                    archive.write(path, path.name)
        commands = {
            'gh': '''#!/usr/bin/python3
import base64, os, pathlib, sys
root = pathlib.Path(os.environ['FIXTURE'])
args = sys.argv[1:]
with open(root / 'calls', 'a') as log: log.write('gh ' + ' '.join(args) + '\\n')
# a flaky connection: the first try of each read and download fails
if os.environ['FAILURE'] == 'flaky' and args[0] in ('api', 'run'):
    tried = root / ('tried-' + base64.urlsafe_b64encode(' '.join(args).encode()).decode()[:200])
    if not tried.exists():
        tried.touch()
        sys.exit(1)
if args[0] == 'api':
    if args[1].endswith('/artifacts'):
        name = args[args.index('--jq') + 1].split('"')[1]
        number = 1 if name.endswith('x86_64') else 2
        print(number, (root / f'artifact-{number}.zip').stat().st_size)
    elif '/commits/' in args[1]:
        count = root / 'main-reads'
        value = int(count.read_text()) if count.exists() else 0
        count.write_text(str(value + 1))
        print(('b' if os.environ['FAILURE'] == 'main-moved' and value else 'a') * 40)
    else:
        path = args[1].split('/contents/')[1].split('?')[0]
        data = (root / path).read_bytes()
        # an earlier release's installer, which was another file
        if os.environ['FAILURE'] == 'readme-pin' and args[1].endswith('?ref=v1.2.2'): data += b'# older'
        print(base64.b64encode(data).decode())
elif args[:2] == ['workflow', 'run']: (root / 'dispatched').touch()
# an earlier run for the same commit, then the one just dispatched
elif args[:2] == ['run', 'list']: print('123' if (root / 'dispatched').exists() else '122')
elif args[:2] == ['run', 'watch']: sys.exit(1 if os.environ['FAILURE'] == 'ci' else 0)
elif args[:2] == ['run', 'view']:
    conclusion = 'failure' if os.environ['FAILURE'] == 'ci' else 'success'
    print('workflow_dispatch\\tmain\\t' + 'a' * 40 + '\\tcompleted\\t' + conclusion)
elif args[:2] == ['auth', 'token']: print('test-token')
''',
            'curl': '''#!/usr/bin/python3
import os, pathlib, sys
root = pathlib.Path(os.environ['FIXTURE'])
args = sys.argv[1:]
url = args[-1]
with open(root / 'calls', 'a') as log: log.write('curl ' + url + '\\n')
if '-w' in args:
    assert any(a.startswith('@') for a in args) and 'test-token' not in ' '.join(args)
    print('https://blob.test/' + url.split('/')[-2], end='')
    sys.exit(0)
data = (root / f'artifact-{url.rsplit("/", 1)[1]}.zip').read_bytes()
out = pathlib.Path(args[args.index('-o') + 1])
have = out.stat().st_size if out.exists() else 0
# a flaky connection: the first try of each download stops halfway
end = len(data) // 2 if os.environ['FAILURE'] == 'flaky' and have == 0 else len(data)
with open(out, 'ab') as f: f.write(data[have:end])
sys.exit(0 if end == len(data) else 18)
''',
            'gpg': '''#!/bin/bash
echo "gpg $*" >> "$FIXTURE/calls"
if [[ "$*" == *--detach-sign* ]]; then
  [[ $FAILURE != signing ]] || exit 1
  touch "${@: -1}.sig"
fi
if [[ "$*" == *--verify* && $FAILURE == signature ]]; then exit 1; fi
if [[ "$*" == *--export* ]]; then echo public-key; fi
if [[ "$*" == *--show-keys* && $FAILURE != no-uid ]]; then echo 'uid:-::::1::x::Test (package signing):'; fi
''',
            'repo-add': '''#!/bin/bash
[[ $FAILURE != database ]] || exit 1
printf '%s\\n' "$4" > "$3"
touch "$3.sig"
files=${3/.db./.files.}
printf '%s\\n' "$4" > "$files"
touch "$files.sig"
for name in db files; do
  database=${3%.db.tar.gz}
  ln -s "$database.$name.tar.gz" "$database.$name"
  ln -s "$database.$name.tar.gz.sig" "$database.$name.sig"
done
''',
            'sleep': '#!/bin/sh\nexit 0\n',
        }
        for name, body in commands.items():
            executable = root / 'bin' / name
            executable.write_text(body)
            executable.chmod(0o755)
        result = subprocess.run(['bash', str(script), '1.2.3'], env={
            **os.environ, 'PATH': f'{root / "bin"}:/usr/bin:/bin',
            'FIXTURE': str(root), 'FAILURE': failure,
        }, capture_output=True, text=True)
        assert (root / 'calls').exists(), result.stderr
        calls = (root / 'calls').read_text()
        if failure and failure not in ('flaky', 'pinned-same'):
            assert result.returncode != 0, result
            assert 'gh release create' not in calls, calls
            if failure in ('ci', 'manifest', 'metadata', 'readme-pin', 'stale-release-tag', 'stale-release-tag-unchanged'):
                assert '--detach-sign' not in calls, calls
            if failure == 'readme-pin':
                assert 'The README installs from v1.2.2' in result.stderr, result.stderr
            if failure in ('stale-release-tag', 'stale-release-tag-unchanged'):
                assert 'install.sh does not pin RELEASE_TAG=v1.2.3' in result.stderr, result.stderr
                assert 'curl ' not in calls, calls
        else:
            assert result.returncode == 0, result.stderr
            assert 'gh release create v1.2.3' in calls
            assert 'gh workflow run ci.yml' in calls, calls
            assert 'gh run watch 123' in calls, calls
            assert f'--target {SHA}' in calls
            assets = next((root / 'dist').glob('release-*/assets'))
            for architecture, database in (('x86_64', 'omacloud'), ('aarch64', 'omacloud-aarch64')):
                alias = assets / f'{database}.db'
                assert not alias.is_symlink()
                assert alias.read_text().strip() == f'omacloud-1.2.3-1-{architecture}.pkg.tar.zst'
            assert (assets / 'install.sh').exists()
            assert calls.index('gh release create') < calls.index('contents/packaging/omarchy-pkgs'), calls
            assert 'the Omarchy recipe was not updated' in result.stderr, result.stderr
            if failure == 'flaky':
                assert "GitHub didn't answer" in result.stderr, result.stderr
                assert 'resuming' in result.stderr, result.stderr
        print(f'{failure or "success"}: passed')


for failure in ('', 'flaky', 'ci', 'manifest', 'metadata', 'signing', 'signature', 'database', 'main-moved', 'no-uid',
                'readme-pin', 'pinned-same', 'stale-release-tag', 'stale-release-tag-unchanged'):
    check(failure)
