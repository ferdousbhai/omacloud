#!/usr/bin/env python3
"""Exercise installer routing and migration with isolated files and commands."""
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time

SOURCE = (Path(__file__).resolve().parents[2] / 'install.sh').read_text()
FINGERPRINT = '52130299581DAD685226900CA89CA1A6A1E74251'


def make_env(root, architecture='x86_64', omarchy_repo=False, omarchy_has_omacloud=False,
             earlier_repo='omacloud', overrides=None, create_home=True):
    """Build an isolated root, fake binaries, and environment for install.sh."""
    etc = root / 'etc'
    (etc / 'pacman.d').mkdir(parents=True)
    tmp = root / 'tmp'
    tmp.mkdir()
    conf = etc / 'pacman.conf'
    original = '[options]\n'
    if omarchy_repo:
        original += '[omarchy]\nServer = https://pkgs.omarchy.org/stable/$arch\n'
    home = root / 'home'
    hooks = home / '.config/omarchy/hooks/pre-refresh-pacman.d'
    if create_home:
        hooks.mkdir(parents=True)
    if earlier_repo:
        original += 'Include = ' + str(etc / f'pacman.d/{earlier_repo}.conf') + '\n'
        (etc / f'pacman.d/{earlier_repo}.conf').write_text(f'[{earlier_repo}]\n')
        if create_home:
            (hooks / earlier_repo).write_text('old hook')
    conf.write_text(original)
    log = root / 'commands'
    bin_dir = root / 'bin'
    bin_dir.mkdir()
    repos = 'echo omarchy' if omarchy_repo else 'true'
    listing = 'echo "omarchy omacloud 0.0.14-1"' if omarchy_has_omacloud else 'echo "omarchy aether 4.32.0-1"'
    uid, gid = os.getuid(), os.getgid()
    commands = {
        'uname': f'echo {architecture}',
        'sudo': 'exec "$@"',
        'curl': 'echo "curl $*" >> "$TEST_LOG"; echo key > "$4"',
        'gpg': f'printf "pub:u:4096:1:A89CA1A6A1E74251:1:::u:::scESC:\\nfpr:::::::::{FINGERPRINT}:\\n"',
        'pacman-key': 'echo "pacman-key $*" >> "$TEST_LOG"',
        'pacman-conf': f'[[ $1 == --repo-list ]] && {repos}',
        'pacman': 'echo "pacman $*" >> "$TEST_LOG"\n'
                  'case "$1" in\n'
                  f'  -Sl) [[ $2 == omarchy ]] || exit 1; {listing} ;;\n'
                  '  -Q) exit 1 ;;\n'
                  'esac',
        'omarchy-pkg-add': 'echo "install $*" >> "$TEST_LOG"',
        'omacloud': 'echo "omacloud $* HOME=$HOME" >> "$TEST_LOG"',
        'getent': f'echo "tester:x:{uid}:{gid}::${{TEST_HOME}}:/bin/bash"',
        'id': 'case "$1" in -gn) echo "$(/usr/bin/id -gn)" ;; -un) echo "$(/usr/bin/id -un)" ;; -u) echo "$(/usr/bin/id -u)" ;; esac',
    }
    if overrides:
        commands.update(overrides)
    username = subprocess.check_output(['id', '-un'], text=True).strip()
    for name, body in commands.items():
        path = bin_dir / name
        path.write_text('#!/bin/bash\n' + body + '\n')
        path.chmod(0o755)
    script = root / 'install.sh'
    script.write_text(SOURCE.replace('/etc/', str(etc) + '/'))
    env = {**os.environ, 'PATH': f'{bin_dir}:/usr/bin:/bin',
           'TMPDIR': str(tmp), 'TEST_LOG': str(log), 'TEST_HOME': str(home),
           'USER': username, 'SUDO_USER': username}
    return etc, conf, original, home, hooks, log, tmp, script, env


def check(architecture, omarchy_repo=False, omarchy_has_omacloud=False, earlier_repo='omacloud'):
    """Run install.sh twice in an isolated root.

    omarchy_repo: pacman.conf lists Omarchy's [omarchy] repository.
    omarchy_has_omacloud: that repository carries omacloud.
    earlier_repo: the repository an earlier install left behind, or None.
    """
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        etc, conf, original, home, hooks, log, tmp, script, env = make_env(
            root, architecture, omarchy_repo, omarchy_has_omacloud, earlier_repo)
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        label = f'{architecture}, omarchy repo={omarchy_repo}, has omacloud={omarchy_has_omacloud}, earlier={earlier_repo}'
        if architecture not in ('x86_64', 'aarch64'):
            assert result.returncode == 1, result
            assert 'Unsupported architecture' in result.stderr, result.stderr
            assert conf.read_text() == original
            assert not log.exists()
            assert (hooks / 'omacloud').read_text() == 'old hook'
        elif omarchy_has_omacloud:
            assert result.returncode == 0, result.stderr
            assert "[omarchy] repository provides omacloud" in result.stdout, result.stdout
            commands_run = log.read_text()
            assert 'install omacloud' in commands_run
            # Nothing of ours is trusted, added or kept.
            assert 'signing-key.asc' not in commands_run
            assert 'pacman-key' not in commands_run
            for database in ('omacloud', 'omacloud-aarch64'):
                assert not (etc / f'pacman.d/{database}.conf').exists()
                assert f'pacman.d/{database}.conf' not in conf.read_text()
                assert not (hooks / database).exists()
            assert '[omarchy]' in conf.read_text()
            if earlier_repo and not (architecture == 'aarch64' and earlier_repo == 'omacloud'):
                assert f'Removing the [{earlier_repo}] repository' in result.stdout, result.stdout
            elif not earlier_repo:
                assert 'Removing the' not in result.stdout, result.stdout
            rerun = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
            assert rerun.returncode == 0, rerun.stderr
            assert 'Removing the' not in rerun.stdout, rerun.stdout
            assert 'Adding the' not in rerun.stdout, rerun.stdout
        else:
            assert result.returncode == 0, result.stderr
            database = 'omacloud' if architecture == 'x86_64' else 'omacloud-aarch64'
            repo_conf = etc / f'pacman.d/{database}.conf'
            assert f'Adding the [{database}] repository' in result.stdout, result.stdout
            assert f'[{database}]' in repo_conf.read_text()
            assert 'Server = https://github.com/ferdousbhai/omacloud/releases/latest/download\n' in repo_conf.read_text()
            assert conf.read_text().count(f'Include = {repo_conf}') == 1
            assert f'releases/download/v0.0.59/{database}-signing-key.asc' in log.read_text()
            assert 'install omacloud' in log.read_text()
            assert 'omacloud skill install' not in log.read_text()
            assert 'Optional coding-agent skill: omacloud skill install' in result.stdout
            assert (hooks / database).exists()
            if omarchy_repo:
                assert '[omarchy]' in conf.read_text()
            if architecture == 'aarch64':
                assert not (etc / 'pacman.d/omacloud.conf').exists()
                assert not (hooks / 'omacloud').exists()
            # Re-running must not duplicate the Include or break the hooks.
            rerun = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
            assert rerun.returncode == 0, rerun.stderr
            assert conf.read_text().count(f'Include = {repo_conf}') == 1
        assert list(tmp.iterdir()) == [], f'leaked temp files in TMPDIR: {list(tmp.iterdir())}'
        assert list(etc.glob('pacman.conf.*')) == [], f'leaked pacman.conf temp files: {list(etc.glob("pacman.conf.*"))}'
        assert list((etc / 'pacman.d').glob('*.conf.*')) == [], f'leaked repo conf temp files'
        print(f'{label}: passed')


def test_remove_repo_getent_failure():
    """remove_repo and add_signed_repo must not abort when getent fails under set -e."""
    for has_omacloud, earlier in ((True, 'omacloud'), (False, None)):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            etc, conf, _, _, _, _, tmp, script, env = make_env(
                root, omarchy_repo=True, omarchy_has_omacloud=has_omacloud,
                earlier_repo=earlier, overrides={'getent': 'exit 2'})
            result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
            assert result.returncode == 0, result.stderr
            if has_omacloud:
                assert not (etc / 'pacman.d/omacloud.conf').exists()
                assert 'pacman.d/omacloud.conf' not in conf.read_text()
            assert list(tmp.iterdir()) == []
            assert list(etc.glob('pacman.conf.*')) == []
    print('remove_repo getent failure guard: passed')


def test_remove_repo_symlink_and_ownership_safety():
    """remove_repo must never unlink through symlinks, foreign-owned paths, or via sudo in $home."""
    # 1. Symlinked pre-refresh-pacman.d pointing at a victim directory.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        etc, _, _, home, _, _, tmp, script, env = make_env(
            root, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud', create_home=False)
        victim_dir = root / 'victim_dir'
        victim_dir.mkdir()
        (victim_dir / 'omacloud').write_text('keep me')
        (victim_dir / 'onecloud').write_text('keep me too')
        (home / '.config/omarchy/hooks').mkdir(parents=True)
        (home / '.config/omarchy/hooks/pre-refresh-pacman.d').symlink_to(victim_dir)
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert (victim_dir / 'omacloud').read_text() == 'keep me'
        assert (victim_dir / 'onecloud').read_text() == 'keep me too'

    # 2. Symlinked intermediate directory (hooks -> victim_hooks).
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        _, _, _, home, _, _, _, script, env = make_env(
            root, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud', create_home=False)
        victim_hooks = root / 'victim_hooks'
        (victim_hooks / 'pre-refresh-pacman.d').mkdir(parents=True)
        (victim_hooks / 'pre-refresh-pacman.d/omacloud').write_text('keep me')
        (home / '.config/omarchy').mkdir(parents=True)
        (home / '.config/omarchy/hooks').symlink_to(victim_hooks)
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert (victim_hooks / 'pre-refresh-pacman.d/omacloud').read_text() == 'keep me'

    # 3. Symlinked hook file itself pointing at a victim file.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        _, _, _, _, hooks, _, _, script, env = make_env(
            root, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud')
        victim_file = root / 'victim_file'
        victim_file.write_text('keep me')
        (hooks / 'omacloud').unlink()
        (hooks / 'omacloud').symlink_to(victim_file)
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert (hooks / 'omacloud').is_symlink()
        assert victim_file.read_text() == 'keep me'

    # 4. Symlinked $home itself pointing at a victim home tree.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        _, _, _, home, _, _, _, script, env = make_env(
            root, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud', create_home=False)
        victim_home = root / 'victim_home'
        (victim_home / '.config/omarchy/hooks/pre-refresh-pacman.d').mkdir(parents=True)
        (victim_home / '.config/omarchy/hooks/pre-refresh-pacman.d/omacloud').write_text('keep me')
        home.symlink_to(victim_home)
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert (victim_home / '.config/omarchy/hooks/pre-refresh-pacman.d/omacloud').read_text() == 'keep me'

    # 5. Foreign-owned hook directory or hook file is never unlinked.
    for target in ('pre-refresh-pacman.d', 'omacloud'):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            fake_stat = (
                f'if [[ $1 == -c && $2 == %u && $3 == */{target} ]]; then echo 9999; exit 0; fi\n'
                'exec /usr/bin/stat "$@"'
            )
            _, _, _, _, hooks, _, _, script, env = make_env(
                root, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud',
                overrides={'stat': fake_stat})
            result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
            assert result.returncode == 0, result.stderr
            assert (hooks / 'omacloud').read_text() == 'old hook'

    # 6. sudo is never invoked on any path inside $home.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        sudo_log = root / 'sudo.log'
        _, _, _, home, hooks, _, _, script, env = make_env(
            root, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud',
            overrides={'sudo': f'echo "$*" >> "{sudo_log}"; exec "$@"'})
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert not (hooks / 'omacloud').exists()
        assert str(home) not in sudo_log.read_text(), sudo_log.read_text()

    print('remove_repo symlink and ownership safety: passed')


def test_atomic_pacman_conf_preserves_permissions():
    """Both remove_repo and add_signed_repo/hook replace pacman.conf atomically and keep its mode."""
    # 1. remove_repo: atomic replace + preserve non-default mode 0640.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        etc, conf, _, _, _, _, tmp, script, env = make_env(
            root, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud')
        conf.chmod(0o640)
        old_ino = conf.stat().st_ino
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert (conf.stat().st_mode & 0o777) == 0o640, oct(conf.stat().st_mode & 0o777)
        assert conf.stat().st_ino != old_ino, 'remove_repo edited pacman.conf in place instead of atomically'
        assert 'pacman.d/omacloud.conf' not in conf.read_text()
        assert list(etc.glob('pacman.conf.*')) == []
        assert list(tmp.iterdir()) == []

    # 2. add_signed_repo + standalone generated hook: atomic replace + preserve mode 0640.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        etc, conf, _, _, hooks, _, tmp, script, env = make_env(
            root, omarchy_repo=True, omarchy_has_omacloud=False, earlier_repo=None)
        conf.chmod(0o640)
        old_ino = conf.stat().st_ino
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert (conf.stat().st_mode & 0o777) == 0o640, oct(conf.stat().st_mode & 0o777)
        assert conf.stat().st_ino != old_ino, 'restore_repo_include edited pacman.conf in place'
        assert list(etc.glob('pacman.conf.*')) == []
        assert list(tmp.iterdir()) == []

        # Simulate `omarchy refresh pacman` stripping our Include, then run the installed hook.
        conf.write_text('[options]\n[omarchy]\nServer = https://pkgs.omarchy.org/stable/$arch\n')
        conf.chmod(0o640)
        hook_old_ino = conf.stat().st_ino
        hook_run = subprocess.run(['bash', str(hooks / 'omacloud')], env=env, capture_output=True, text=True)
        assert hook_run.returncode == 0, hook_run.stderr
        assert (conf.stat().st_mode & 0o777) == 0o640, oct(conf.stat().st_mode & 0o777)
        assert conf.stat().st_ino != hook_old_ino
        assert f'Include = {etc}/pacman.d/omacloud.conf' in conf.read_text()
        assert list(etc.glob('pacman.conf.*')) == []
        assert list(tmp.iterdir()) == []

    # 3. Symlinked pacman.conf (managed dotfile) is written through, not replaced.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        etc, conf, original, _, _, _, tmp, script, env = make_env(
            root, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud')
        target = root / 'managed-pacman.conf'
        target.write_text(original)
        conf.unlink()
        conf.symlink_to(target)
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert conf.is_symlink()
        assert 'pacman.d/omacloud.conf' not in target.read_text()
        assert list(etc.glob('pacman.conf.*')) == []
        assert list(tmp.iterdir()) == []

    # 4. Bind-mount fallback when mv over pacman.conf fails: succeeds without leaving temp files.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        etc, conf, _, _, _, _, tmp, script, env = make_env(
            root, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud',
            overrides={'mv': 'if [[ "${@: -1}" == */pacman.conf ]]; then exit 1; fi; exec /usr/bin/mv "$@"'})
        result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert 'pacman.d/omacloud.conf' not in conf.read_text()
        assert list(etc.glob('pacman.conf.*')) == []
        assert list(tmp.iterdir()) == []

    print('atomic pacman.conf replacement preserving permissions: passed')


def test_trap_cleans_up_temp_files_on_error():
    """Temporary downloaded keys and staging files are cleaned up on errors and signals."""
    failure_cases = [
        ('curl failure', {'curl': 'echo partial > "$4"; exit 22'}),
        ('gpg mismatch', {'gpg': 'printf "pub:u:4096:1:0000:1:::u:::scESC:\\nfpr:::::::::0000000000000000000000000000000000000000:\\n"'}),
        ('pacman-key --add failure', {'pacman-key': '[[ $1 == --add ]] && exit 1; exit 0'}),
        ('pacman-key --lsign-key failure', {'pacman-key': '[[ $1 == --lsign-key ]] && exit 1; exit 0'}),
    ]
    for label, overrides in failure_cases:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            etc, _, _, _, _, _, tmp, script, env = make_env(
                root, omarchy_repo=False, earlier_repo=None, overrides=overrides)
            result = subprocess.run(['bash', str(script)], env=env, capture_output=True, text=True)
            assert result.returncode != 0, f'{label} unexpectedly succeeded'
            assert list(tmp.iterdir()) == [], f'{label} leaked temp files: {list(tmp.iterdir())}'
            assert list(etc.glob('pacman.conf.*')) == []
            assert list((etc / 'pacman.d').glob('*.conf.*')) == []

    # SIGTERM while pacman-key --add holds the downloaded key must clean up TMPDIR.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        ready = root / 'ready'
        etc, _, _, _, _, _, tmp, script, env = make_env(
            root, omarchy_repo=False, earlier_repo=None,
            overrides={'pacman-key': f'touch "{ready}"; exec sleep 30'})
        proc = subprocess.Popen(
            ['bash', str(script)], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            start_new_session=True)
        try:
            deadline = time.monotonic() + 5
            while not ready.exists() and time.monotonic() < deadline:
                assert proc.poll() is None
                time.sleep(0.02)
            assert ready.exists(), 'pacman-key did not start in time'
            assert len(list(tmp.iterdir())) == 1, f'expected key file in TMPDIR, got {list(tmp.iterdir())}'
            os.killpg(proc.pid, signal.SIGTERM)
            rc = proc.wait(timeout=5)
            assert rc != 0
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
        assert list(tmp.iterdir()) == [], f'SIGTERM leaked temp files: {list(tmp.iterdir())}'
        assert list(etc.glob('pacman.conf.*')) == []

    print('trap cleanup on error and signal: passed')


def test_release_pin_and_opt_in_skill():
    """Initial install uses the pinned release, then switches unless --pin-release; skill is opt-in."""
    # --pin-release keeps the pinned release URL in pacman.d/omacloud.conf.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        etc, _, _, _, _, log, tmp, script, env = make_env(root, earlier_repo=None)
        result = subprocess.run(['bash', str(script), '--pin-release'], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        repo_conf = (etc / 'pacman.d/omacloud.conf').read_text()
        assert 'Server = https://github.com/ferdousbhai/omacloud/releases/download/v0.0.59\n' in repo_conf
        assert 'omacloud skill install' not in log.read_text()
        assert 'Optional coding-agent skill: omacloud skill install' in result.stdout
        assert list(tmp.iterdir()) == []

    # Existing coding-agent skill skips the optional skill install hint.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        _, _, _, home, _, log, tmp, script, env = make_env(root, earlier_repo=None)
        (home / '.agents/skills/omacloud').mkdir(parents=True)
        (home / '.agents/skills/omacloud/SKILL.md').write_text('# omacloud skill\n')
        result = subprocess.run(['bash', str(script), '--pin-release'], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert 'Optional coding-agent skill' not in result.stdout
        assert 'Updates arrive with the rest of the system through omarchy update.' in result.stdout
        assert list(tmp.iterdir()) == []

    # --with-skill installs the coding-agent skill for the user.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        _, _, _, home, _, log, tmp, script, env = make_env(root, earlier_repo=None)
        result = subprocess.run(['bash', str(script), '--with-skill'], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert f'omacloud skill install HOME={home}\n' in log.read_text()
        assert 'Coding agents have the omacloud skill (take it out with: omacloud skill remove)' in result.stdout
        assert list(tmp.iterdir()) == []

    # --with-skill reports a refused skill without failing the install.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        _, _, _, _, _, log, tmp, script, env = make_env(
            root, earlier_repo=None,
            overrides={'omacloud': 'echo "omacloud $*" >> "$TEST_LOG"; exit 1'})
        result = subprocess.run(['bash', str(script), '--with-skill'], env=env, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        assert 'omacloud skill install' in log.read_text()
        assert 'The agent skill was not installed. To see why: omacloud skill install' in result.stdout
        assert list(tmp.iterdir()) == []

    # Unknown flags fail cleanly before changing anything.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        _, conf, original, _, _, log, _, script, env = make_env(root, earlier_repo=None)
        result = subprocess.run(['bash', str(script), '--bogus'], env=env, capture_output=True, text=True)
        assert result.returncode == 1
        assert "Unknown option '--bogus'" in result.stderr
        assert conf.read_text() == original
        assert not log.exists()

    print('release pin and opt-in skill: passed')


for machine in ('x86_64', 'aarch64', 'riscv64'):
    check(machine)
for machine in ('x86_64', 'aarch64'):
    # [omarchy] without omacloud: our repository as before.
    check(machine, omarchy_repo=True)
    check(machine, omarchy_repo=True, earlier_repo=None)
    # [omarchy] with omacloud: install from it, fresh or replacing ours.
    check(machine, omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo=None)
check('x86_64', omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud')
check('aarch64', omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud-aarch64')
# An old ARM install with the wrong-architecture repository.
check('aarch64', omarchy_repo=True, omarchy_has_omacloud=True, earlier_repo='omacloud')
test_remove_repo_getent_failure()
test_remove_repo_symlink_and_ownership_safety()
test_atomic_pacman_conf_preserves_permissions()
test_trap_cleans_up_temp_files_on_error()
test_release_pin_and_opt_in_skill()
