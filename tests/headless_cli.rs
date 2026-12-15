use std::process::Command;

#[test]
fn interactive_setup_leaves_agent_login_to_the_login_command() {
    let root = tempfile::tempdir().unwrap();
    let output = Command::new("python3").args(["-B", "-c", r#"
import os
import pathlib
import pty
import subprocess
import sys

frag, root = sys.argv[1:]
root = pathlib.Path(root)
config = root / 'config' / 'frag'
config.mkdir(parents=True)
agent = root / 'claude'
agent.write_text('#!/bin/sh\ntouch "$HOME/login-was-started"\n')
agent.chmod(0o700)
(config / 'config.toml').write_text(f'[agents.claude]\nbinary = "{agent}"\n')
home = root / 'home'
home.mkdir()
env = dict(os.environ, HOME=str(home), PATH=f"{root}:{os.environ['PATH']}",
           XDG_CONFIG_HOME=str(root / 'config'), XDG_DATA_HOME=str(root / 'data'),
           XDG_STATE_HOME=str(root / 'state'), XDG_CACHE_HOME=str(root / 'cache'))
master, slave = pty.openpty()
try:
    os.write(master, b'\n')
    result = subprocess.run([frag, 'setup', '--agents', 'claude', '--copy', 'none'],
                            stdin=slave, capture_output=True, text=True, cwd=home, env=env, timeout=15)
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert 'Log in once per agent with frag login' in result.stdout, result.stdout
    assert not (home / 'login-was-started').exists()
finally:
    os.close(slave)
    os.close(master)
"#, env!("CARGO_BIN_EXE_frag")]).arg(root.path()).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
#[cfg(target_os = "linux")]
fn suspend_requires_job_control_and_restores_mouse() {
    let root = tempfile::tempdir().unwrap();
    let output = Command::new("python3").args(["-B", "-c", r#"
import os, pathlib, pty, select, signal, sys, termios, time

frag, root = sys.argv[1:]
root = pathlib.Path(root)
config = root / 'config' / 'frag'
config.mkdir(parents=True)
(config / 'config.toml').write_text('[frag]\nconfigured = true\nagents = []\n')
env = dict(os.environ, HOME=str(root), TERM='xterm-256color', NO_COLOR='1', FRAG_BIN=frag,
           PATH='/usr/bin:/bin', PS1='ready> ', HISTFILE='/dev/null',
           XDG_CONFIG_HOME=str(root / 'config'), XDG_DATA_HOME=str(root / 'data'),
           XDG_STATE_HOME=str(root / 'state'), XDG_CACHE_HOME=str(root / 'cache'))

def expect(marker):
    global data
    deadline = time.monotonic() + 6
    while marker not in data:
        remaining = deadline - time.monotonic()
        assert remaining > 0 and select.select([fd], [], [], remaining)[0], (mode, marker)
        chunk = os.read(fd, 65536)
        if b'\x1b[6n' in data[-3:] + chunk:
            os.write(fd, b'\x1b[1;1R')
        data += chunk
    data = data.split(marker, 1)[1]

for mode, argv in [('direct', [frag]), ('sh', ['sh', '-c', '"$FRAG_BIN"; exit $?']),
                   ('interactive', ['bash', '--noprofile', '--norc', '-i']),
                   ('wrapped', ['bash', '--noprofile', '--norc', '-i'])]:
    data = b''
    pid, fd = pty.fork()
    if not pid:
        os.chdir(root)
        os.execvpe(argv[0], argv, env)
    try:
        termios.tcsetwinsize(fd, (30, 120))
        interactive = mode in ('interactive', 'wrapped')
        if interactive:
            expect(b'ready> ')
            command = b'"$FRAG_BIN"' if mode == 'interactive' else b"""sh -c '"$FRAG_BIN"; exit $?'"""
            os.write(fd, command + b'\n')
        expect(b'\x1b[?1002h')
        os.write(fd, b'\x1a')
        expect(b'\x1b[?1002l')
        if interactive:
            expect(b'ready> ')
            assert os.tcgetpgrp(fd) == pid
            os.write(fd, b'fg\n')
        expect(b'\x1b[?1002h')
        os.write(fd, b'q')
        expect(b'\x1b[?1002l')
        if interactive:
            expect(b'ready> ')
            os.write(fd, b'exit\n')
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            child, status = os.waitpid(pid, os.WNOHANG)
            if child:
                pid = None
                assert status == 0, mode
                break
            time.sleep(.02)
        assert pid is None, mode
    finally:
        if pid:
            group = os.tcgetpgrp(fd)
            if group > 0:
                os.killpg(group, signal.SIGCONT)
            os.kill(pid, signal.SIGHUP)
        os.close(fd)
        if pid:
            os.waitpid(pid, 0)
"#, env!("CARGO_BIN_EXE_frag")]).arg(root.path()).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}
