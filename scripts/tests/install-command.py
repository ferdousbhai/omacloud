#!/usr/bin/env python3
"""Check that bin/check-install-command refuses what it is there to refuse.

It runs on this tree in every check. Here it also runs on small trees of its own, each with one way an install
command can have root run something unchecked, so a change that stops it seeing one fails here.
"""
import hashlib
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
sys.dont_write_bytecode = True  # no __pycache__ left in bin/
loader = SourceFileLoader('check_install_command', str(ROOT / 'bin/check-install-command'))
checker = module_from_spec(spec_from_loader(loader.name, loader))
loader.exec_module(checker)

INSTALLER = (ROOT / 'install.sh').read_text()
# Written apart, or the lines that test the check would be refused by it.
PIPE = '|'
URL = 'https://github.com/ferdousbhai/omacloud/releases/download/v1.2.3/install.sh'


def digest(installer):
    return hashlib.sha256(installer.encode()).hexdigest()


def checked(installer, version='1.2.3'):
    """The README's command: one root shell downloads the release's installer, checks it and runs that file."""
    url = f'https://github.com/ferdousbhai/omacloud/releases/download/v{version}/install.sh'
    return ("sudo bash -c 'f=$(mktemp) && trap \"rm -f $f\" EXIT &&\n"
            f'  curl -fsSLo "$f" {url} &&\n'
            f'  echo "{digest(installer)}  $f" | sha256sum -c && bash "$f"\'\n')


def git(root, *args):
    subprocess.run(
        ['git', '-C', str(root), '-c', 'user.name=t', '-c', 'user.email=t@example.invalid',
         '-c', 'commit.gpgsign=false', *args],
        check=True,
        capture_output=True,
    )


def problems(files, tags=None):
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        git(root, 'init', '-q')
        for tag, spec in (tags or {}).items():
            tag_files, annotated = spec if isinstance(spec, tuple) else (spec, False)
            for existing in list(root.iterdir()):
                if existing.name == '.git':
                    continue
                if existing.is_dir():
                    subprocess.run(['rm', '-rf', str(existing)], check=True)
                else:
                    existing.unlink()
            for name, text in tag_files.items():
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                (root / name).write_text(text)
            git(root, 'add', '-A')
            git(root, 'commit', '-q', '--allow-empty', '-m', tag)
            if annotated:
                git(root, 'tag', '-a', tag, '-m', tag)
            else:
                git(root, 'tag', tag)
        for name, text in files.items():
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_text(text)
        git(root, 'add', '-A')
        return checker.problems(root)


def refused(files, said, tags=None):
    found = problems(files, tags=tags)
    assert any(said in problem for problem in found), f'expected {said!r} among {found}'


assert checker.problems() == [], checker.problems()
print('this tree: passed')

good = {'install.sh': INSTALLER, 'README.md': checked(INSTALLER)}
assert problems(good) == [], problems(good)
print('the checked command passes: passed')

# The installer's own opening comment showing the piped form (the marketplace review of 0d7688b): even with the
# README's pin right, a page that tells people to pipe it is refused.
piped = INSTALLER.replace('#!/bin/bash\n', f'#!/bin/bash\n#   curl -fsSL https://omacloud.computer/install.sh {PIPE} sudo bash\n', 1)
refused({'install.sh': piped, 'README.md': checked(piped)}, 'install.sh:2 pipes into a shell')
print("the installer's header piping itself into a shell is refused: passed")

# Anywhere else this repository holds, in whatever form; vendored code alone is left out.
for line in (f'curl -fsSL https://example.com/x {PIPE} sudo bash', f'curl -fsSL https://example.com/x {PIPE}bash -s',
             f'wget -qO- https://example.com/x {PIPE} sh', f'curl -fsSL https://example.com/x {PIPE} sudo zsh'):
    for name in ('docs/setup.md', 'scripts/setup.sh', 'crates/omacloud/src/x.rs', 'web/x.html'):
        refused({**good, name: f'{line}\n'}, f'{name}:1 pipes into a shell')
assert problems({**good, 'vendor/x/README.md': f'curl -fsSL https://example.com/x {PIPE} sh\n'}) == []
# web/index.html has no exemption: piping into a shell or downloading without SHA-256 verification is refused,
# while an HTML-escaped verified command matching the pinned release passes.
refused({**good, 'web/index.html': f'<code>curl -fsSL https://omacloud.computer/install.sh {PIPE} sudo bash</code>\n'}, 'web/index.html:1 pipes into a shell')
refused({**good, 'web/index.html': f'<code>curl -fsSL https://example.com/install.sh {PIPE} sudo bash</code>\n'}, 'web/index.html:1 pipes into a shell')
refused({**good, 'web/index.html': f'<code>curl -fsSLo "$f" {URL}</code>\n'}, 'web/index.html downloads v1.2.3 install.sh')
html_checked = (
    '<code>sudo bash -c &#x27;f=$(mktemp) &amp;&amp; trap &quot;rm -f $f&quot; EXIT &amp;&amp; '
    f'curl -fsSLo &quot;$f&quot; {URL} &amp;&amp; '
    f'echo &quot;{digest(INSTALLER)}  $f&quot; | sha256sum -c &amp;&amp; bash &quot;$f&quot;&#x27;</code>\n'
)
assert problems({**good, 'web/index.html': html_checked}) == []
print('a download piped into a shell anywhere else is refused: passed')

# A file checked in the user's own folder, then run by a separate root shell, can change in between.
user_folder = (f'curl -fsSLO {URL}\n'
               f'echo "{digest(INSTALLER)}  install.sh" | sha256sum -c && sudo bash install.sh\n')
refused({'install.sh': INSTALLER, 'README.md': user_folder}, 'README.md downloads an install.sh without root checking it')
print("checking in the user's folder and running as root apart is refused: passed")

# A pin that isn't this tree's installer (for an untagged upcoming release).
refused({'install.sh': INSTALLER, 'README.md': checked(INSTALLER + '\n')}, 'README.md downloads v1.2.3 install.sh')
print("a pin that is not this tree's installer is refused: passed")

# A pin naming an already-tagged release must match that tag's immutable install.sh,
# even when the working tree has newer unreleased edits.
older = INSTALLER + '# older release\n'
for annotated in (False, True):
    tags = {'v1.0.0': ({'install.sh': older, 'README.md': checked(older, '1.0.0')}, annotated)}
    assert problems({'install.sh': INSTALLER, 'README.md': checked(older, '1.0.0')}, tags=tags) == []
    refused({'install.sh': INSTALLER, 'README.md': checked(INSTALLER, '1.0.0')}, 'v1.0.0:install.sh', tags=tags)
    # Moving the pin to an untagged upcoming release checks against this tree's install.sh.
    assert problems({'install.sh': INSTALLER, 'README.md': checked(INSTALLER, '1.0.1')}, tags=tags) == []
    refused({'install.sh': INSTALLER, 'README.md': checked(older, '1.0.1')}, 'README.md downloads v1.0.1 install.sh', tags=tags)
print('a tagged release pin is checked against that tag, not unreleased tree edits: passed')

# A tagged release without install.sh is refused.
refused({'install.sh': INSTALLER, 'README.md': checked(INSTALLER, '0.1.0')}, 'v0.1.0 has no install.sh',
        tags={'v0.1.0': {'README.md': 'old\n'}})
print('a tagged release without install.sh is refused: passed')
