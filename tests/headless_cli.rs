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
