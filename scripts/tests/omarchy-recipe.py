#!/usr/bin/env python3
"""Check that the Omarchy recipe builds the same package as pkgbuild/PKGBUILD.

The two differ only in where the source comes from: ours archives this
checkout and takes its version from git (so it needs git), the recipe
downloads a tag's tarball. Dependencies, architectures, options, license and
what build(), check() and package() run must match.
"""
import difflib
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
OURS = ROOT / 'pkgbuild/PKGBUILD'
RECIPE = ROOT / 'packaging/omarchy-pkgs/omacloud/PKGBUILD'
ARRAYS = ('depends', 'optdepends', 'makedepends', 'arch', 'options', 'license')
FUNCTIONS = ('build', 'check', 'package')
# Lines allowed to differ: entering the source directory (a checkout copy vs
# the tarball's directory) and our rustup pin.
IGNORED = re.compile(r'^\s*(cd \S+|export RUSTUP_TOOLCHAIN=stable);?$')


def describe(pkgbuild):
    """Extract all arrays and functions from a PKGBUILD in a single bash call."""
    parts = ['source "$1"']
    for name in ARRAYS:
        parts.append(f'printf "===ARRAY {name}===\\n"; printf "%s\\n" "${{{name}[@]}}"')
    for name in FUNCTIONS:
        parts.append(f'printf "===FUNC {name}()===\\n"; declare -f {name}')
    out = subprocess.run(
        ['bash', '--noprofile', '--norc', '-c', '; '.join(parts), '_', str(pkgbuild)],
        check=True, capture_output=True, text=True,
    ).stdout
    fields, current, is_func = {}, None, False
    for line in out.splitlines():
        if line.startswith('===ARRAY ') and line.endswith('==='):
            current, is_func = line[9:-3], False
            fields[current] = []
        elif line.startswith('===FUNC ') and line.endswith('==='):
            current, is_func = line[8:-3], True
            fields[current] = []
        elif current is not None:
            if not (is_func and IGNORED.match(line)):
                fields[current].append(line)
    return fields


def differences(ours, recipe):
    ours, recipe = describe(ours), describe(recipe)
    ours['makedepends'] = [name for name in ours['makedepends'] if name != 'git']  # pkgver() runs git
    return ['\n'.join(difflib.unified_diff(ours[field], recipe[field], f'pkgbuild/PKGBUILD {field}',
                                           f'recipe {field}', lineterm=''))
            for field in ours if ours[field] != recipe[field]]


drift = differences(OURS, RECIPE)
assert not drift, 'The Omarchy recipe drifted from pkgbuild/PKGBUILD:\n' + '\n'.join(drift)
print('recipe matches pkgbuild/PKGBUILD: passed')

# The check itself catches a change in each kind of field.
for old, new in (("'gtk4'", "'gtk4' 'openssl'"),
                 ("options=('!debug' '!lto')", "options=('!debug')"),
                 ('-p omacloud-core --lib', '-p omacloud-core'),
                 ('${CARGO_TARGET_DIR:-target}/release/omacloud-app', '${CARGO_TARGET_DIR:-target}/release/omacloud-gtk')):
    with tempfile.TemporaryDirectory() as directory:
        changed = Path(directory) / 'PKGBUILD'
        shutil.copy(RECIPE, changed)
        text = changed.read_text()
        assert old in text, old
        changed.write_text(text.replace(old, new, 1))
        assert differences(OURS, changed), f'not caught: {old} -> {new}'
print('drift is caught: passed')

# build() and check() run in one makepkg shell; check() must not append RUSTFLAGS twice and recompile all crates.
for pkgbuild in (OURS, RECIPE):
    out = subprocess.run(
        ['bash', '--noprofile', '--norc', '-euo', 'pipefail', '-c', r'''
            source "$1"
            srcdir=$(mktemp -d)
            trap 'rm -rf "$srcdir"' EXIT
            mkdir -p "$srcdir/$pkgname" "$srcdir/$pkgname-$pkgver"
            cargo() { printf '%s\n' "$RUSTFLAGS"; }
            (cd "$srcdir"; build; cd "$srcdir"; check)
        ''', '_', str(pkgbuild)],
        check=True, capture_output=True, text=True,
        env={'PATH': '/usr/bin:/bin', 'HOME': '/tmp', 'RUSTFLAGS': '-C opt-level=3'},
    ).stdout.splitlines()
    assert len(out) == 2 and out[0] == out[1], f'{pkgbuild}: RUSTFLAGS changed between build() and check(): {out!r}'
print('RUSTFLAGS stable across build() and check(): passed')
