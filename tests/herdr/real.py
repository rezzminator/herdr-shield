#!/usr/bin/env python3
"""Pinned real-server fault tests. Every external process belongs to this jail."""
import argparse
import fcntl
import hashlib
import json
import os
import pathlib
import pty
import select
import signal
import socket
import struct
import subprocess
import termios
import threading
import time

# The Herdr release every real-server test runs against; make check downloads and verifies the same pin.
PINS = dict(line.split('=', 1) for line in (pathlib.Path(__file__).resolve().parents[2] / 'pins.env').read_text().splitlines()
            if line and not line.startswith('#'))


def identity(pid):
    try:
        stat = pathlib.Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()
        return (pid, stat[19], stat[0])
    except FileNotFoundError:
        return None


def live(pid):
    state = identity(pid)
    return state is not None and state[2] not in ('Z', 'X')


def wait(predicate, seconds=15):
    deadline = time.monotonic() + seconds
    last = None
    while time.monotonic() < deadline:
        try:
            result = predicate()
            if result:
                return result
        except (FileNotFoundError, ConnectionRefusedError, EOFError, json.JSONDecodeError) as error:
            last = error
        time.sleep(0.05)
    raise TimeoutError(f'predicate timeout; last={last}')


class ProcessRecords(list):
    def __init__(self, root):
        super().__init__()
        self.path = root / 'owned-processes.jsonl'

    def append(self, value):
        process, observed, role = value
        assert observed is not None, 'ERROR: started process identity was not recorded'
        with self.path.open('a') as output:
            output.write(json.dumps(dict(pid=process.pid, start=observed[1], role=role)) + '\n')
        super().append(value)


class Jail:
    def __init__(self, root, herdr, shield):
        assert root.is_absolute() and root.is_dir() and not root.is_symlink()
        assert hashlib.sha256(pathlib.Path(herdr).read_bytes()).hexdigest() == PINS['HERDR_SHA256'], 'pinned Herdr artifact required'
        self.root = root / f'h{os.getpid()}'
        assert not self.root.exists(), 'fresh jail required'
        self.root.mkdir(mode=0o700)
        self.herdr, self.shield = herdr, shield
        self.processes, self.units, self.clients, self.logs = ProcessRecords(self.root), set(), [], []
        # Every record ever read, by holder ID: a holder that ended deliberately drops its own
        # record, so the survivor census never relies on the records still on disk.
        self.seen = {}
        self.client_output = []
        self.handoff_pending = False
        self.env = {'HOME': str(self.root), 'PATH': '/usr/bin:/bin', 'TERM': 'xterm-256color',
                    'LANG': 'C.UTF-8', 'SHELL': '/bin/sh', 'HERDR_SHIELD_TEST_PREFIX': 'herdr-shield-test-', 'HERDR_SHIELD_TEST_BIN':shield}
        for key, value in [('XDG_CONFIG_HOME', 'c'), ('XDG_STATE_HOME', 's'),
                           ('XDG_DATA_HOME', 'd'), ('XDG_CACHE_HOME', 'k'), ('XDG_RUNTIME_DIR', 'r')]:
            path = self.root / value
            path.mkdir(mode=0o700)
            self.env[key] = str(path)
        config = self.root / 'c/herdr'
        config.mkdir(mode=0o700)
        (config / 'config.toml').write_text(
            'onboarding = false\n[terminal]\ndefault_shell = ' + json.dumps(shield) +
            '\nshell_mode = "non_login"\n[session]\nresume_agents_on_restore = false\n')
        self.socket = config / 'herdr.sock'
        self.env['HERDR_SOCKET_PATH'] = str(self.socket)
        keep_config = self.root / 'c/herdr-shield'
        keep_config.mkdir(mode=0o700)
        dummy = self.root / 'dummy-shell'
        fixture = pathlib.Path(__file__).resolve().parents[1] / 'fakes/dummy.sh'
        dummy.write_bytes(fixture.read_bytes())
        dummy.chmod(0o700)
        (keep_config / 'config.json').write_text(json.dumps({'shell': str(dummy), 'args': []}))
        (keep_config / 'config.json').chmod(0o600)
        plugin=self.root/'plugin'
        (plugin/'bin').mkdir(parents=True,mode=0o700)
        source_root=pathlib.Path(__file__).resolve().parents[2]
        (plugin/'herdr-plugin.toml').write_bytes((source_root/'herdr-plugin.toml').read_bytes())
        (plugin/'bin/herdr-shield').write_bytes(pathlib.Path(shield).read_bytes())
        (plugin/'bin/herdr-shield').chmod(0o700)
        self.plugin=plugin

    def guard(self):
        assert self.socket == self.root / 'c/herdr/herdr.sock'
        assert self.env['HERDR_SOCKET_PATH'] == str(self.socket)
        assert self.socket.is_relative_to(self.root)
        assert pathlib.Path(self.env['HOME']) == self.root
        for key in ('XDG_CONFIG_HOME', 'XDG_STATE_HOME', 'XDG_DATA_HOME', 'XDG_CACHE_HOME', 'XDG_RUNTIME_DIR'):
            assert pathlib.Path(self.env[key]).is_relative_to(self.root)
        assert not self.root.is_symlink()
        print('GUARD', self.socket, flush=True)

    def command(self, *args):
        self.guard()
        return subprocess.run([self.herdr, *args], cwd=self.root, env=self.env,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=15, text=True)

    def api(self, method, params=None, *, endpoint=None):
        self.guard()
        endpoint=self.socket if endpoint is None else endpoint
        if endpoint!=self.socket:
            assert endpoint.name=='herdr-api.sock' and endpoint.parent.parent==self.root/'r/herdr-shield'
            assert len(endpoint.parent.name)==32 and all(ch in '0123456789abcdef' for ch in endpoint.parent.name)
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(8)
            connection.connect(str(endpoint))
            connection.sendall(json.dumps({'id': 'test', 'method': method, 'params': params or {}}).encode() + b'\n')
            data = bytearray()
            while b'\n' not in data:
                chunk = connection.recv(65536)
                if not chunk:
                    raise EOFError('owned API EOF')
                data.extend(chunk)
                assert len(data) <= 1024 * 1024
        response = json.loads(data.split(b'\n', 1)[0])
        if 'error' in response:
            raise RuntimeError(response['error'])
        return response['result']

    def server(self):
        self.guard()
        log = open(self.root / f'server-{len(self.processes)}.log', 'wb')
        self.logs.append(log)
        process = subprocess.Popen([self.herdr, 'server'], env=self.env, cwd=self.root,
                                   stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        self.processes.append((process, identity(process.pid), 'server'))
        print('START server', process.pid, flush=True)
        wait(lambda: self.api('ping')['protocol'] == 22)
        return process

    def client(self):
        self.guard()
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 32, 100, 0, 0))
        def terminal_session():
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
        process = subprocess.Popen([self.herdr], env=self.env, cwd=self.root, stdin=slave,
                                   stdout=slave, stderr=slave, preexec_fn=terminal_session)
        os.close(slave)
        self.processes.append((process, identity(process.pid), 'client'))
        stop = threading.Event()
        output = bytearray()
        self.client_output.append(output)
        def drain():
            while not stop.is_set():
                if select.select([master], [], [], 0.1)[0]:
                    try:
                        chunk = os.read(master, 65536)
                        if not chunk:
                            return
                        output.extend(chunk)
                        if len(output) > 2 * 1024 * 1024:
                            del output[:-1024 * 1024]
                    except OSError:
                        return
        thread = threading.Thread(target=drain, daemon=True)
        thread.start()
        self.clients.append((master, stop, thread))
        print('START client', process.pid, flush=True)
        return process

    def metadata(self):
        results = []
        directory = self.root / 's/herdr-shield'
        for path in directory.glob('*.json'):
            if len(path.stem) == 32:
                value = json.loads(path.read_text())
                if value.get('unit'):
                    assert value['unit'].startswith('herdr-shield-test-')
                    self.units.add(value['unit'])
                self.seen[value['id']] = value
                results.append(value)
        return results

    def keep(self, *args):
        self.guard()
        return subprocess.run([self.shield, *args], env=self.env, cwd=self.root,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=15)

    def terminate(self, process, sig=signal.SIGTERM):
        record = next(entry for entry in self.processes if entry[0] is process)
        if process.poll() is None:
            observed = identity(process.pid)
            if observed is None or observed[2] in ('Z', 'X'):
                process.wait(timeout=1)
                print('CLEANUP', record[2], process.pid, process.returncode, flush=True)
                return
            assert record[1] is not None and observed[:2] == record[1][:2]
            try:
                environment = pathlib.Path(f'/proc/{process.pid}/environ').read_bytes().split(b'\0')
            except (PermissionError, FileNotFoundError) as error:
                try:
                    process.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    raise error
                print('CLEANUP', record[2], process.pid, process.returncode, flush=True)
                return
            for name in ('HOME', 'XDG_CONFIG_HOME', 'XDG_STATE_HOME', 'XDG_DATA_HOME', 'XDG_CACHE_HOME', 'XDG_RUNTIME_DIR'):
                assert (name + '=' + self.env[name]).encode() in environment, 'ERROR: process outside owned jail: ' + name
            os.kill(process.pid, sig)
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.kill(process.pid, signal.SIGKILL)
                process.wait(timeout=5)
        print('CLEANUP', record[2], process.pid, process.returncode, flush=True)

    def close(self):
        adoption_error = None
        cleanup_errors = []
        if self.handoff_pending:
            for attempt in range(2):
                try:
                    self.record_handoff_server()
                    break
                except (AssertionError, OSError) as error:
                    adoption_error = error
                    print('ERROR handoff ownership could not be verified; no signal sent; attempt', attempt + 1, repr(error), flush=True)
        self.metadata()
        for process, _, _ in reversed(self.processes):
            for attempt in range(2):
                try:
                    self.terminate(process)
                    break
                except (OSError, subprocess.TimeoutExpired, AssertionError) as error:
                    cleanup_errors.append(repr(error))
                    print('ERROR exact owned-process cleanup failed; attempt', attempt + 1, repr(error), flush=True)
        bus = f'unix:path=/run/user/{os.getuid()}/bus'
        unit_env = dict(self.env, DBUS_SESSION_BUS_ADDRESS=bus)
        for unit in sorted(self.units):
            assert unit.startswith('herdr-shield-test-') and unit.endswith('.service')
            for action in ('stop', 'reset-failed'):
                result = subprocess.run(['systemctl', '--user', f'--machine={os.getuid()}@.host', action, unit], env=unit_env,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=15)
                print('CLEANUP unit', unit, action, result.returncode, flush=True)
        for master, stop, thread in self.clients:
            stop.set()
            thread.join(timeout=2)
            os.close(master)
        for log in self.logs:
            log.close()
        survivors = [process.pid for process, _, _ in self.processes if live(process.pid)]
        self.metadata()
        for meta in self.seen.values():
            for key in ('holder', 'child'):
                # A record read long ago names a PID another process may reuse: match its start.
                recorded = meta.get(key)
                observed = recorded and identity(recorded['pid'])
                if observed and observed[1] == str(recorded['start']) and observed[2] not in ('Z', 'X'):
                    survivors.append(recorded['pid'])
        print('CLEANUP survivors', survivors, flush=True)
        assert not survivors, f'ERROR: owned survivors {survivors}'
        for path in self.root.rglob('*.sock'):
            assert path.is_relative_to(self.root) and not path.is_symlink()
            if path.is_socket():
                path.unlink()
        remaining=[str(path) for path in self.root.rglob('*.sock') if path.is_socket()]
        print('CLEANUP socket survivors',remaining,flush=True)
        assert not remaining
        if adoption_error is not None:
            raise RuntimeError('handoff ownership verification failed during cleanup') from adoption_error
        if cleanup_errors:
            raise RuntimeError('owned-process cleanup required recovery: ' + '; '.join(cleanup_errors))

    def record_handoff_server(self):
        self.guard()
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(5)
            connection.connect(str(self.socket))
            new_pid, uid, _ = struct.unpack('3i', connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        assert uid == os.getuid()
        if any(process.pid == new_pid for process, _, _ in self.processes):
            return new_pid
        environment = pathlib.Path(f'/proc/{new_pid}/environ').read_bytes().split(b'\0')
        assert ('HOME=' + str(self.root)).encode() in environment
        assert pathlib.Path(f'/proc/{new_pid}/exe').resolve() == pathlib.Path(self.herdr).resolve()
        class Imported:
            pid = new_pid
            returncode = None
            def poll(self):
                if not live(self.pid):
                    self.returncode = 0
                return self.returncode
            def wait(self, timeout):
                wait(lambda: not live(self.pid), timeout)
                self.returncode = 0
                return 0
        self.processes.append((Imported(), identity(new_pid), 'handoff-server'))
        self.handoff_pending = False
        return new_pid


def exercise(jail):
    version = jail.command('--version')
    assert version.returncode == 0 and PINS['HERDR_VERSION'] in version.stdout, version.stdout
    print('ARTIFACT herdr sha256', hashlib.sha256(pathlib.Path(jail.herdr).read_bytes()).hexdigest(), flush=True)
    print('ARTIFACT shield sha256', hashlib.sha256(pathlib.Path(jail.shield).read_bytes()).hexdigest(), flush=True)
    server = jail.server()
    jail.api('plugin.link', {'path':str(jail.plugin)})
    plugins=jail.api('plugin.list')
    assert 'herdr-shield' in json.dumps(plugins)
    print('PASS isolated Herdr parsed pinned manifest and linked private test copy',flush=True)
    client = jail.client()
    panes = wait(lambda: jail.api('pane.list')['panes'])
    pane = panes[0]['pane_id']
    initial_terminal_id = panes[0]['terminal_id']
    meta = wait(lambda: next((m for m in jail.metadata() if m['binding']['pane'] == pane and m['state'] == 'running'), None))
    original = identity(meta['child']['pid'])
    holder = identity(meta['holder']['pid'])
    boot=pathlib.Path('/proc/sys/kernel/random/boot_id').read_text().strip()
    assert meta['child']['boot']==boot and meta['holder']['boot']==boot
    assert original and holder
    jail.api('pane.send_text', {'pane_id': pane, 'text': 'tick\r'})
    wait(lambda: 'COUNTER=1' in jail.api('pane.read', {'pane_id': pane, 'source': 'visible'})['read']['text'])
    wait(lambda: any('session' in p.name for p in jail.root.rglob('*.json')))
    jail.terminate(server, signal.SIGKILL)
    jail.terminate(client)
    assert identity(original[0])[:2] == original[:2], 'child lost on SIGKILL'
    assert identity(holder[0])[:2] == holder[:2], 'holder lost on SIGKILL'
    server = jail.server()
    client = jail.client()
    wait(lambda: 'ambiguouspaneinstance' in ''.join(jail.api('pane.read', {'pane_id': pane, 'source': 'visible'})['read']['text'].split()))
    restored_terminal_id = jail.api('pane.get', {'pane_id': pane})['pane']['terminal_id']
    assert restored_terminal_id != initial_terminal_id, 'cold restore did not exercise changed internal TerminalId'
    assert next(m for m in jail.metadata() if m['id']==meta['id'])['binding']['server']['pid']!=server.pid
    listed=jail.keep('list','--json')
    assert listed.returncode==0,listed.stderr
    coverage=json.loads(listed.stdout)
    assert next(p for p in coverage['panes'] if p['pane_id']==pane)['status']=='UNPROTECTED'
    retained=next(h for h in coverage['holders'] if h['id']==meta['id'])
    assert retained['orphan'] and 'ambiguous pane instance' in retained['reason']
    assert retained['cleanup']=='herdr-shield kill '+meta['id']
    assert identity(original[0])[:2]==original[:2]
    print('PASS ambiguous cold restore: explicit refusal, UNPROTECTED replacement, retained orphan with exact cleanup command',flush=True)
    jail.api('pane.send_text', {'pane_id':pane,'text':'attach '+meta['id']+'\r'})
    wait(lambda: 'COUNTER=1' in jail.api('pane.read', {'pane_id': pane, 'source': 'visible'})['read']['text'])
    jail.api('pane.send_text', {'pane_id': pane, 'text': 'tick\r'})
    wait(lambda: 'COUNTER=2' in jail.api('pane.read', {'pane_id': pane, 'source': 'visible'})['read']['text'])
    assert identity(original[0])[:2] == original[:2]
    assert pathlib.Path('/proc/sys/kernel/random/boot_id').read_text().strip()==boot
    assert len([m for m in jail.metadata() if m['binding']['pane'] == pane]) == 1
    print('PASS kill9 crash: same child/holder boot-start identity, counter 1 -> 2, no duplicate', flush=True)
    print('PASS reattach redraw: independently read Herdr cells contain preserved counter', flush=True)
    for _ in range(2):
        result = jail.keep('reconcile')
        assert result.returncode == 0, result.stderr
    jail.api('pane.split', {'target_pane_id': pane, 'direction': 'right'})
    other = wait(lambda: next((p['pane_id'] for p in jail.api('pane.list')['panes'] if p['pane_id'] != pane), None))
    other_meta = wait(lambda: next((m for m in jail.metadata() if m['binding']['pane'] == other and m['state'] == 'running'), None))
    time.sleep(0.3)
    jail.api('pane.close', {'pane_id': other})
    wait(lambda: not live(other_meta['child']['pid']))
    assert live(original[0]), 'close killed unrelated holder'
    print('PASS close-vs-crash: authenticated close kills matching child; crash retains original', flush=True)
    # This command intentionally bypasses the default-shell launch door.
    before_layout = {p['pane_id'] for p in jail.api('pane.list')['panes']}
    jail.api('layout.apply', {'workspace_id': 'w1', 'tab_label': 'unprotected', 'focus': False,
                             'root': {'type': 'pane', 'command': ['/bin/sh', '-c', 'read value']}})
    respawn_pane = next(p['pane_id'] for p in jail.api('pane.list')['panes'] if p['pane_id'] not in before_layout)
    before_layout.add(respawn_pane)
    jail.api('layout.apply', {'workspace_id': 'w1', 'tab_label': 'unprotected-replacement', 'focus': False,
                             'root': {'type': 'pane', 'command': ['/bin/sh', '-c', 'read value']}})
    plain_respawn = next(p['pane_id'] for p in jail.api('pane.list')['panes'] if p['pane_id'] not in before_layout)
    listed = jail.keep('list', '--json')
    assert listed.returncode == 0, listed.stderr
    coverage = json.loads(listed.stdout)
    assert any(p['status'] == 'UNPROTECTED' and p['reason'] for p in coverage['panes'])
    assert len(coverage['coverage']) == 14
    print('PASS explicit layout command visibly UNPROTECTED; complete 14-door coverage report', flush=True)
    moved = jail.api('pane.move', {'pane_id':pane, 'destination':{'type':'new_workspace'}, 'focus':True})
    previous_pane = pane
    pane = moved['move_result']['pane']['pane_id']
    assert pane != previous_pane
    wait(lambda: any(m['id']==meta['id'] and m['binding']['pane']==pane for m in jail.metadata()))
    jail.api('pane.send_text', {'pane_id': pane, 'text': 'tick\r'})
    wait(lambda: 'COUNTER=3' in jail.api('pane.read', {'pane_id': pane, 'source': 'visible'})['read']['text'])
    assert identity(original[0])[:2] == original[:2]
    print('PASS pane move: new public identity rebound to the original holder and child', flush=True)
    intermediate=pane
    moved=jail.api('pane.move',{'pane_id':pane,'destination':{'type':'new_workspace'},'focus':True})
    pane=moved['move_result']['pane']['pane_id']
    rebound=wait(lambda: next((m for m in jail.metadata() if m['id']==meta['id'] and m['binding']['pane']==pane),None))
    assert {previous_pane,intermediate}.issubset({binding['pane'] for binding in rebound['history']})
    relay=jail.root/'r/herdr-shield'/meta['id']/'herdr-api.sock'
    for historical in (previous_pane,intermediate):
        assert jail.api('pane.get',{'pane_id':historical},endpoint=relay)['pane']['pane_id']==pane
    assert identity(original[0])[:2]==original[:2]
    print('PASS two real pane moves: complete intermediate alias history routes both old pane IDs to current holder',flush=True)
    # Handoff is intentionally a named gap unless the combined restart is exercised below.
    before_generation=next(m for m in jail.metadata() if m['id']==meta['id'])['generation']
    before_handoff_terminal = jail.api('pane.get', {'pane_id': pane})['pane']['terminal_id']
    jail.handoff_pending = True
    result = jail.api('server.live_handoff', {'import_exe': jail.herdr, 'expected_protocol': 22, 'expected_version': PINS['HERDR_VERSION']})
    print('HANDOFF result', result, flush=True)
    wait(lambda: server.poll() is not None)
    new_pid = jail.record_handoff_server()
    assert new_pid != server.pid
    assert identity(original[0])[:2] == original[:2]
    rebound=False
    try:
        rebound=wait(lambda: next((m for m in jail.metadata() if m['id']==meta['id'] and m['binding']['server']['pid']==new_pid),None))
    except TimeoutError:
        pass
    assert rebound, 'holder did not rebind to the independently verified handoff server'
    jail.api('pane.send_text', {'pane_id': pane, 'text': 'tick\r'})
    wait(lambda: 'COUNTER=4' in jail.api('pane.read', {'pane_id': pane, 'source': 'visible'})['read']['text'])
    assert next(m for m in jail.metadata() if m['id']==meta['id'])['generation']==before_generation+1
    assert jail.api('pane.get', {'pane_id': pane})['pane']['terminal_id'] != before_handoff_terminal, 'handoff did not exercise changed internal TerminalId'
    print('PASS same-binary handoff: original child retained, server generation rebound, counter input 3 -> 4 verified', flush=True)
    # Imported launch argv has a real respawn-shell-on-exit path in pinned Herdr.
    # One replacement uses the wrapper, the other a deliberately plain configured shell.
    jail.api('pane.send_text', {'pane_id': respawn_pane, 'text': 'finish\r'})
    replacement = wait(lambda: next((m for m in jail.metadata() if m['binding']['pane'] == respawn_pane and m['state'] == 'running'), None))
    wait(lambda: next(p for p in json.loads(jail.keep('list', '--json').stdout)['panes'] if p['pane_id'] == respawn_pane)['status'] == 'PROTECTED')
    config = jail.root / 'c/herdr/config.toml'
    saved_config = config.read_text()
    config.write_text(saved_config.replace(json.dumps(jail.shield), json.dumps(str(jail.root / 'dummy-shell'))))
    jail.api('server.reload_config')
    old_shell = jail.api('pane.process_info', {'pane_id': plain_respawn})['process_info']['shell_pid']
    try:
        jail.api('pane.send_text', {'pane_id': plain_respawn, 'text': 'finish\r'})
        wait(lambda: jail.api('pane.process_info', {'pane_id': plain_respawn})['process_info']['shell_pid'] != old_shell)
        value = json.loads(jail.keep('action-list').stdout)
        row = next(p for p in value['panes'] if p['pane_id'] == plain_respawn)
        assert row['status'] == 'UNPROTECTED' and row['reason']
        assert live(replacement['child']['pid']) and live(original[0])
    finally:
        config.write_text(saved_config)
        jail.api('server.reload_config')
    print('PASS imported saved-launch argv and real production shell respawn: wrapper replacement PROTECTED; plain replacement visibly UNPROTECTED; unrelated holders retained', flush=True)
    jail.api('pane.close', {'pane_id':pane})
    wait(lambda: not live(original[0]))
    print('PASS close after move and handoff targets the original child', flush=True)
    print('NOTE: cross-version installer handoff and physical mouse hardware are outside the v1 acceptance boundary', flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--herdr', required=True)
    parser.add_argument('--shield', required=True)
    parser.add_argument('--root', type=pathlib.Path, required=True)
    args = parser.parse_args()
    jail = Jail(args.root, str(pathlib.Path(args.herdr).resolve()), str(pathlib.Path(args.shield).resolve()))
    try:
        exercise(jail)
    finally:
        jail.close()


if __name__ == '__main__':
    main()
