#!/usr/bin/env python3
"""Run scripts/check-links.sh on programs compiled here.

It passes a program that links what it may and needs no newer glibc than it
may, and refuses, by name, a library that is not listed and a glibc above the
ceiling. The libraries are made up and built here under the names that matter,
so the test needs only cc and readelf, and no GTK.
"""
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'scripts/check-links.sh'


def cc(directory, *arguments):
    subprocess.run(['cc', *arguments], cwd=directory, check=True, capture_output=True)


def check(*arguments, env=None):
    result = subprocess.run(['bash', str(SCRIPT), *map(str, arguments)], env=env, capture_output=True, text=True)
    assert not result.stdout, result.stdout
    return result.returncode, result.stderr


def passes(*arguments, env=None):
    code, said = check(*arguments, env=env)
    assert (code, said) == (0, ''), (arguments, said)


def refused(words, *arguments, env=None):
    code, said = check(*arguments, env=env)
    assert code == 1 and words in said, (arguments, code, said)
    return said


with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    (root / 'main.c').write_text('int main(void) { return 0; }\n')
    (root / 'library.c').write_text('int library(void) { return 0; }\n')
    (root / 'uses.c').write_text('int library(void); int main(void) { return library(); }\n')
    # One made-up library under a name nothing allows, one under libcurl's, one under GTK's.
    for soname in ('libssl.so.4', 'libcurl.so.4', 'libgtk-4.so.1'):
        folder = root / soname
        folder.mkdir()
        cc(root, '-shared', '-fPIC', f'-Wl,-soname,{soname}', '-o', folder / 'liblibrary.so', 'library.c')
    for folder in ('cli', 'cli-curl', 'cli-ssl', 'cli-gtk', 'app-gtk', 'app-ssl'):
        (root / folder).mkdir()
    cli, app = root / 'cli/omacloud', root / 'app-gtk/omacloud-app'
    cli_curl = root / 'cli-curl/omacloud'
    cc(root, '-o', cli, 'main.c')
    cc(root, '-o', cli_curl, 'uses.c', '-Llibcurl.so.4', '-llibrary')
    cc(root, '-o', root / 'cli-ssl/omacloud', 'uses.c', '-Llibssl.so.4', '-llibrary')
    cc(root, '-o', root / 'cli-gtk/omacloud', 'uses.c', '-Llibgtk-4.so.1', '-llibrary')
    cc(root, '-o', app, 'uses.c', '-Llibgtk-4.so.1', '-llibrary')
    cc(root, '-o', root / 'app-ssl/omacloud-app', 'uses.c', '-Llibssl.so.4', '-llibrary')

    passes('2.39', cli)
    passes('2.39', cli_curl, app)
    print('programs within their libraries and glibc: passed')

    refused(f'{root}/cli-ssl/omacloud links libssl.so.4, which', '2.39', root / 'cli-ssl/omacloud')
    refused(f'{root}/app-ssl/omacloud-app links libssl.so.4, which', '2.39', root / 'app-ssl/omacloud-app')
    # GTK is the window's alone: the command may not link it.
    refused(f'{root}/cli-gtk/omacloud links libgtk-4.so.1, which', '2.39', root / 'cli-gtk/omacloud')
    # One refused program refuses the lot, and the others are still read.
    said = refused('links libssl.so.4', '2.39', cli, root / 'cli-ssl/omacloud', root / 'cli-gtk/omacloud')
    assert 'links libgtk-4.so.1' in said and f'{cli} ' not in said, said
    print('a library that is not listed is refused: passed')

    # Whatever glibc this compiler makes a C program need, it is above 2.1; versions compare as numbers.
    said = refused(f'{cli} needs glibc 2.', '2.1', cli)
    assert 'above the 2.1 the package allows' in said, said
    passes('2.100', cli)
    print('a glibc above the ceiling is refused: passed')

    # Non-English locales must not bypass glibc version or DT_RELR checks: check-links.sh enforces LC_ALL=C.
    non_c_env = {k: v for k, v in os.environ.items() if k != 'LC_ALL'}
    non_c_env['LANGUAGE'] = 'fr'
    locales = subprocess.run(['locale', '-a'], capture_output=True, text=True).stdout.splitlines() if shutil.which('locale') else []
    if any(loc.lower() in ('en_us.utf8', 'en_us.utf-8') for loc in locales):
        non_c_env['LANG'] = 'en_US.UTF-8'
    refused(f'{cli} needs glibc 2.', '2.1', cli, env=non_c_env)

    # Deterministic fake readelf that localizes "Name:" -> "Nom:" unless LC_ALL=C and LANGUAGE is unset.
    real_readelf = shutil.which('readelf')
    assert real_readelf, 'readelf not found in PATH'
    fake_bin = root / 'fake-readelf'
    fake_bin.mkdir()
    fake_readelf = fake_bin / 'readelf'
    fake_readelf.write_text(
        '#!/usr/bin/env bash\n'
        f'out=$({shlex.quote(real_readelf)} "$@") || exit $?\n'
        'if [[ ${LC_ALL:-} != C || -n ${LANGUAGE:-} ]]; then\n'
        '  out=${out//Name:/Nom:}\n'
        'fi\n'
        'printf \'%s\\n\' "$out"\n'
    )
    fake_readelf.chmod(0o755)
    fake_env = {**non_c_env, 'PATH': f'{fake_bin}:{non_c_env["PATH"]}'}
    refused(f'{cli} needs glibc 2.', '2.1', cli, env=fake_env)
    passes('2.100', cli, env=fake_env)

    # Same locale check for GLIBC_ABI_DT_RELR (which imposes a glibc 2.36 floor).
    relr_bin = root / 'fake-relr-readelf'
    relr_bin.mkdir()
    relr_readelf = relr_bin / 'readelf'
    relr_readelf.write_text(
        '#!/usr/bin/env bash\n'
        'if [[ $1 == -dW ]]; then\n'
        '  printf \' 0x0000000000000001 (NEEDED) Shared library: [libc.so.6]\\n\'\n'
        'elif [[ ${LC_ALL:-} == C && -z ${LANGUAGE:-} ]]; then\n'
        '  printf \'  0x0010:   Name: GLIBC_2.2.5  Flags: none  Version: 2\\n\'\n'
        '  printf \'  0x0020:   Name: GLIBC_ABI_DT_RELR  Flags: none  Version: 3\\n\'\n'
        'else\n'
        '  printf \'  0x0010:   Nom: GLIBC_2.2.5  Fanions: aucun  Version: 2\\n\'\n'
        '  printf \'  0x0020:   Nom: GLIBC_ABI_DT_RELR  Fanions: aucun  Version: 3\\n\'\n'
        'fi\n'
    )
    relr_readelf.chmod(0o755)
    relr_env = {**non_c_env, 'PATH': f'{relr_bin}:{non_c_env["PATH"]}'}
    refused('needs glibc 2.36, above the 2.35', '2.35', cli, env=relr_env)
    passes('2.36', cli, env=relr_env)
    print('non-English locales cannot bypass glibc or DT_RELR checks: passed')

    # What is not a program is refused, not passed over.
    (root / 'script').write_text('echo hello\n')
    refused('is not a program readelf can read', '2.39', root / 'script')
    code, said = check('2.39')
    assert code == 2 and 'usage' in said, said
    print('what is not a program is refused: passed')

# Both recipes run it on the two programs the package installs.
LINE = 'scripts/check-links.sh 2.39 "$pkgdir/usr/bin/omacloud" "$pkgdir/usr/lib/omacloud/omacloud-app"'
for recipe in ('pkgbuild/PKGBUILD', 'packaging/omarchy-pkgs/omacloud/PKGBUILD'):
    assert f'  {LINE}' in (ROOT / recipe).read_text().splitlines(), f'{recipe} does not run the link check in package()'
assert 'scripts/check-links.sh 2.39 "$target/debug/omacloud" "$target/debug/omacloud-app"' in (ROOT / 'bin/check').read_text()
print('the recipes and bin/check run it: passed')
