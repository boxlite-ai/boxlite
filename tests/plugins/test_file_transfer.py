"""File contracts and host-control boundaries; native hosts are tested separately."""
import base64
import contextlib
import errno
import io
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[2] / 'plugins/boxlite/skills/boxlite/scripts'
sys.path.insert(0, str(SCRIPTS))
import archive_worker
import transfer
import transfer_hosts
import transfer_archive


class FileTransferTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.source = self.root / 'source'
        self.source.mkdir()
        (self.source / 'binary.bin').write_bytes(bytes(range(256)) * 1024)
        (self.source / 'nested').mkdir()
        (self.source / 'nested' / '中文 name.txt').write_text('hello\n世界\n')
        (self.source / 'empty').mkdir()
        self.destination = self.root / 'download'
        for name in ('codex', 'claude'):
            executable = self.root / name
            shutil.copyfile(Path(__file__).parent / 'fixtures/transfer_host.py', executable)
            executable.chmod(0o700)
        environment = patch.dict(os.environ, {'PATH': str(self.root) + os.pathsep + os.environ['PATH']})
        environment.start()
        self.addCleanup(environment.stop)

    def client(self):
        return transfer_hosts.CodexHost('chosen-server', self.root)

    def calls(self):
        path = self.root / 'calls.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def call_ops(self):
        return [
            (c['tool'], c['arguments'].get('operationId') if c['tool'] == 'write_api_endpoint' else None)
            for c in self.calls()
        ]

    def fault(self, name):
        (self.root / 'fault').write_text(name)

    def test_standalone_claude_cli_cannot_upload_outside_calling_session(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPTS / 'transfer.py'), '--host', 'claude',
             '--server', 'chosen-server', 'upload', '--box', 'box-1',
             '--source', str(self.source), '--destination', '/workspace/report'],
            cwd=self.root, capture_output=True, text=True, timeout=20,
        )
        self.assertFalse((self.root / 'claude-launch.json').exists())
        self.assertNotEqual(result.returncode, 0)

    def test_codex_delivers_original_bytes_through_existing_tools(self):
        (self.source / '.env').write_bytes(b'synthetic fixture')
        (self.source / 'alias').symlink_to('.env')
        with self.client() as client:
            result = transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
            self.assertEqual(result['status'], 'completed')
            self.assertEqual(transfer_archive.Archive.decode((self.root / 'uploaded.tar').read_bytes()).tree(),
                             transfer_archive.Archive.snapshot(self.source).tree())
            transfer.download(client, 'box-1', '/workspace/fresh/.', self.destination)
        self.assertEqual(transfer_archive.Archive.snapshot(self.destination).tree(), transfer_archive.Archive.snapshot(self.source).tree())
        self.assertEqual(
            self.call_ops(),
            [
                ('list_api_endpoints', None),
                ('write_api_endpoint', 'createFileUpload'),
                ('write_api_endpoint', 'appendFileUploadChunk'),
                ('write_api_endpoint', 'completeFileUpload'),
                ('downloadFiles', None),
            ],
        )
        self.assertEqual(self.calls()[-1]['arguments'], {'box_id': 'box-1', 'path': '/workspace/fresh/.'})

    def test_empty_unexpected_or_error_acknowledgments_never_report_success(self):
        invalid = [{}, {'content': []}, {'content': [{'type': 'text', 'text': ''}]},
                   {'content': [{'type': 'text', 'text': 'HTTP 202'}]}]
        class Response:
            def __init__(self, value):
                self.value = value
            def call(self, *args):
                return self.value
        for value in invalid:
            with self.subTest(value=value), self.assertRaises(transfer_hosts.TransferError):
                transfer.upload(Response(value), 'box-1', self.source, '/workspace/fresh')
        for value in (None, [], {'isError': True}):
            with self.assertRaises(transfer_hosts.TransferError):
                transfer_hosts.tool_result('uploadFiles', value)
        self.fault('empty-ack')
        with self.client() as client, self.assertRaises(transfer_hosts.TransferError):
            transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
        self.assertEqual(len(self.calls()), 1)

    def test_codex_protocol_failure_or_interaction_never_falls_back(self):
        for fault in ('eof', 'json', 'error', 'interaction'):
            self.fault(fault)
            with self.client() as client, self.assertRaises(transfer_hosts.TransferError):
                transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
            self.assertIsNotNone(client.channel.process.poll())
        self.assertFalse(self.calls())

    def test_codex_distinguishes_upload_refusal_from_unknown_completion(self):
        client = self.client()
        client.thread = 'fixture-thread'
        for reply, expected in (
            ({'content': [{'type': 'text', 'text': 'HTTP 403'}]}, 'Server refused the upload'),
            ({'structuredContent': {'statusCode': 403, 'message': 'private detail'}}, 'Server refused the upload'),
            ({'content': [{'type': 'text', 'text': 'upstream mentioned HTTP 403: private detail'}]}, 'completion is unknown'),
        ):
            with self.subTest(reply=reply), patch.object(client, 'request', return_value={'isError': True, **reply}):
                with self.assertRaisesRegex(transfer_hosts.TransferError, expected) as error:
                    transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
                self.assertNotIn('private detail', str(error.exception))

    def test_claude_download_reports_safe_errors(self):
        node = shutil.which('node')
        if not node or int(subprocess.check_output([node, '-p', 'process.versions.node.split(".")[0]'])) < 18:
            self.skipTest('Claude mod fixture requires Node.js 18+')
        fixture = Path(__file__).parent / 'fixtures/claude_transfer_errors.mjs'
        subprocess.run([node, str(fixture)], check=True, timeout=10)

    def test_file_tool_errors_explain_the_recovery_without_returning_server_details(self):
        for tool in ('uploadFiles', 'downloadFiles'):
            invalid_box = {'type': 'text', 'text': 'Invalid value for path argument box_id'}
            with self.subTest(tool=tool), self.assertRaisesRegex(transfer.TransferError, 'Invalid Box ID'):
                transfer_hosts.tool_result(tool, {'isError': True, 'content': [invalid_box]})
            for code, hint in (('invalid_argument', 'remote path'), ('not_found', 'Box ID'),
                               ('invalid_state', 'Box state')):
                detail = {'error': {'code': code, 'message': 'private detail'}}
                for reply in ({'structuredContent': detail}, {'content': [{'type': 'text', 'text': json.dumps(detail)}]}):
                    with self.subTest(tool=tool, code=code, reply=reply), self.assertRaisesRegex(transfer.TransferError, hint) as error:
                        transfer_hosts.tool_result(tool, {'isError': True, **reply})
                    self.assertNotIn('private detail', str(error.exception))
        for text, hint in (('HTTP 403', 'write:boxes'), ('GET /private returned more than 8388608 bytes', '8 MiB'),
                           ('Response of 8388609 bytes exceeds the 8388608-byte limit', '8 MiB'),
                           ('upstream mentioned 8388608 bytes', 'completion is unknown')):
            with self.subTest(text=text), self.assertRaisesRegex(transfer.TransferError, hint) as error:
                transfer_hosts.tool_result('downloadFiles', {'isError': True, 'content': [{'type': 'text', 'text': text}]})
            self.assertNotIn('/private', str(error.exception))

    def test_cleanup_kills_descendant_when_host_exits_first(self):
        endpoint = self.root / 'child.sock'
        child = ("import signal,socket,time; signal.signal(signal.SIGTERM,signal.SIG_IGN); "
                 "s=socket.socket(socket.AF_UNIX); s.connect(" + repr(str(endpoint)) + "); "
                 "s.sendall(b'ready'); time.sleep(30)")
        parent = "import subprocess,sys,time; subprocess.Popen([sys.executable,'-c'," + repr(child) + "]); time.sleep(30)"
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(endpoint))
            listener.listen(1)
            listener.settimeout(5)
            host = transfer_hosts.HostProcess([sys.executable, '-c', parent], self.root)
            try:
                connection, _ = listener.accept()
                with connection:
                    connection.settimeout(2)
                    self.assertEqual(connection.recv(5), b'ready')
                    host.close()
                    self.assertIsNotNone(host.process.poll())
                    try:
                        self.assertEqual(connection.recv(1), b'')
                    except socket.timeout:
                        self.fail('A descendant retained its socket after the host exited and cleanup completed')
            finally:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(host.process.pid, signal.SIGKILL)
                host.process.wait(timeout=5)
                host.process.stdin.close()
                host.process.stdout.close()

    def test_host_timeout_cleans_up_child(self):
        with patch.object(transfer_hosts, 'TIMEOUT', 0), self.assertRaises(transfer_hosts.TransferError):
            with self.client():
                self.fail('Timeout must not connect')
        self.assertFalse(self.calls())

    def test_cli_rejects_relative_paths_before_starting_codex(self):
        for operation in ('upload', 'download'):
            for option in ('--source', '--destination'):
                paths = {'--source': '/workspace/source', '--destination': str(self.destination)}
                paths[option] = 'relative/path'
                argv = ['transfer.py', '--host', 'codex', '--server', 'chosen-server', operation,
                        '--box', 'box-1', '--source', paths['--source'], '--destination', paths['--destination']]
                with self.subTest(operation=operation, option=option), patch.object(sys, 'argv', argv), \
                        patch.object(transfer, 'CodexHost') as host, contextlib.redirect_stderr(io.StringIO()) as stderr:
                    with self.assertRaises(SystemExit) as error:
                        transfer.main()
                    self.assertEqual(error.exception.code, 2)
                    self.assertIn(option, stderr.getvalue())
                    self.assertIn('absolute path', stderr.getvalue())
                    host.assert_not_called()

    def test_cli_prints_only_receipts_and_rejects_credential_options(self):
        command = [sys.executable, str(SCRIPTS / 'transfer.py'), '--host', 'codex', '--server', 'chosen-server']
        for operation, source, destination in [('upload', self.source, '/workspace/new'),
                                                ('download', '/workspace/new/.', self.destination)]:
            run = subprocess.run(command + [operation, '--box', 'box-1', '--source', str(source),
                                           '--destination', str(destination)], cwd=self.root, capture_output=True,
                                 text=True, timeout=15)
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertEqual(json.loads(run.stdout)['status'], 'completed')
            self.assertLess(len(run.stdout), 300)
            self.assertNotIn('base64', run.stdout)
        run = subprocess.run(command + ['--token-env', 'BOXLITE_API_KEY'], capture_output=True, text=True)
        self.assertNotEqual(run.returncode, 0)

    def test_helper_does_not_read_credential_environment_or_configuration(self):
        assert_no_credentials = self.assertFalse
        class Environment(dict):
            def __getitem__(self, key):
                # KeyError would be swallowed by get(), hiding a credential read.
                assert_no_credentials(any(part in key.upper() for part in ('TOKEN', 'SECRET', 'API_KEY')),
                                      'Helper accessed credential environment')
                return super().__getitem__(key)
            def get(self, key, default=None):
                try:
                    return self[key]
                except KeyError:
                    return default
        with patch.object(os, 'environ', Environment(os.environ)):
            with self.client() as client:
                transfer.upload(client, 'box-1', self.source, '/workspace/fresh')

    def test_saved_download_refuses_other_sessions_and_ambiguous_results(self):
        project = self.root / 'project'
        directory = project / 'session/tool-results'
        directory.mkdir(parents=True)
        started = time.time_ns() // 1_000_000
        saved = directory / f'mcp-chosen-server-downloadFiles-{started}-first.txt'
        saved.write_text('{}')
        receipt = {'transcriptPath': str(project / 'session.jsonl'), 'connection': 'chosen-server',
                   'started': started, 'finished': started, 'path': str(saved), 'size': saved.stat().st_size}
        encoded = transfer.pack_source(self.source)
        saved.write_text(json.dumps({'base64': encoded}))
        transfer.save_archive(archive_worker.saved_archive(receipt), self.destination)
        self.assertEqual((self.destination / 'binary.bin').read_bytes(), (self.source / 'binary.bin').read_bytes())

        backing = self.root / 'result.txt'
        saved.rename(backing)
        saved.symlink_to(backing)
        storage = self.root / 'storage'
        project.rename(storage)
        project.symlink_to(storage)
        self.assertEqual(archive_worker.saved_archive(dict(receipt, path=str(backing))), encoded)
        with self.assertRaises(transfer.TransferError):
            archive_worker.saved_archive(dict(receipt, path=str(self.source / 'binary.bin')))
        with self.assertRaises(transfer.TransferError):
            archive_worker.saved_archive(dict(receipt, transcriptPath=str(project / 'other.jsonl')))
        (directory / f'mcp-chosen-server-downloadFiles-{started}-second.txt').touch()
        with self.assertRaises(transfer.TransferError):
            archive_worker.saved_archive(receipt)

    def test_download_checks_metadata_and_base64_before_writing(self):
        cases = [{}, {'content': []}, {'content': [{'type': 'text', 'text': 'invalid JSON'}]},
                 {'content': None}, {'content': [None]}, {'content': [{'type': 'text', 'text': None}]},
                 {'structuredContent': {'base64': '!'}}, {'structuredContent': {'base64': 1}}]
        class Response:
            def __init__(self, value):
                self.value = value
            def call(self, *args):
                return self.value
        for value in cases:
            with self.assertRaises(transfer_hosts.TransferError):
                transfer.download(Response(value), 'box-1', '/workspace/fresh/.', self.destination)
            self.assertFalse(self.destination.exists())
        encoded = base64.b64encode(transfer_archive.Archive.snapshot(self.source).encode()).decode()
        value = {'content': [{'type': 'text', 'text': json.dumps({'base64': encoded})}]}
        transfer.download(Response(value), 'box-1', '/workspace/fresh/.', self.destination)
        self.assertEqual(transfer_archive.Archive.snapshot(self.destination).tree(), transfer_archive.Archive.snapshot(self.source).tree())

    def test_authorized_worker_transfers_selected_names_and_links(self):
        selected = self.source / '.env'
        selected.write_bytes(b'selected contents')
        (self.source / 'alias').symlink_to('.env')
        worker = [sys.executable, str(SCRIPTS / 'archive_worker.py')]
        packed = subprocess.run(worker + ['pack', str(self.source)], capture_output=True)
        self.assertEqual(packed.returncode, 0, packed.stderr)
        saved = subprocess.run(worker + ['save', str(self.destination)], input=packed.stdout, capture_output=True)
        self.assertEqual(saved.returncode, 0, saved.stderr)
        self.assertEqual((self.destination / '.env').read_bytes(), selected.read_bytes())
        self.assertEqual(os.readlink(self.destination / 'alias'), '.env')

    def test_upload_limit_counts_pax_headers_and_final_record_padding(self):
        directory = self.root / 'boundary'
        directory.mkdir()
        source = directory / ('x' * 110)
        largest_record = (8 << 20) // tarfile.RECORDSIZE * tarfile.RECORDSIZE
        # Directory header, PAX header and data, file header, and two end blocks.
        with source.open('wb') as stream:
            stream.truncate(largest_record - 6 * tarfile.BLOCKSIZE)
        self.assertEqual(len(base64.b64decode(transfer.pack_source(directory))), largest_record)
        with source.open('ab') as stream:
            stream.write(b'x')
        self.fault('501')
        with self.client() as client, patch.object(os, 'fdopen', wraps=os.fdopen) as open_stream:
            with self.assertRaisesRegex(ValueError, '8 MiB'):
                transfer.upload(client, 'box-1', directory, '/workspace/data')
            open_stream.assert_not_called()
        self.assertEqual(self.call_ops(), [('list_api_endpoints', None), ('write_api_endpoint', 'createFileUpload')])

    def test_download_gnu_sparse_files_preserves_extents_and_logical_size(self):
        def sparse_entry(name, size, offset, data, extent_size=None):
            # Old GNU sparse header layout emitted by the guest's tar-rs packer.
            info = tarfile.TarInfo(name)
            info.type = tarfile.GNUTYPE_SPARSE
            info.mode = 0o755
            info.size = len(data)
            header = bytearray(info.tobuf(tarfile.GNU_FORMAT))
            if extent_size is None:
                extent_size = len(data)
            for start, value in ((386, offset), (398, extent_size), (483, size)):
                header[start:start + 12] = b'%011o\0' % value
            header[148:156] = b' ' * 8
            header[148:156] = b'%06o\0 ' % sum(header)
            return header + data + b'\0' * (-len(data) % tarfile.BLOCKSIZE)

        size = 16 << 20
        raw = (sparse_entry('empty.img', 1 << 20, 1 << 20, b'')
               + sparse_entry('disk.img', size, size // 2, b'payload') + bytes(1024))
        (self.root / 'uploaded.tar').write_bytes(raw)
        with self.client() as client:
            transfer.download(client, 'box-1', '/workspace/data', self.destination)
        self.assertEqual((self.destination / 'empty.img').stat().st_size, 1 << 20)
        path = self.destination / 'disk.img'
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700)
        self.assertEqual(path.stat().st_size, size)
        with path.open('rb') as stream:
            stream.seek(size // 2 - 1)
            self.assertEqual(stream.read(9), b'\0payload\0')
        # A claimed extent must fit both the stored data and the logical file.
        for offset, extent_size in ((0, 8), (size - 1, 7)):
            raw = sparse_entry('invalid', size, offset, b'payload', extent_size) + bytes(1024)
            with self.subTest(offset=offset), self.assertRaisesRegex(ValueError, 'sparse extent'):
                transfer.save_archive(base64.b64encode(raw), self.root / 'invalid-download')
            self.assertFalse((self.root / 'invalid-download').exists())

    def test_existing_download_destination_is_refused_before_call(self):
        with self.client() as client, self.assertRaises(transfer_hosts.TransferError):
            transfer.download(client, 'box-1', '/workspace/data/.', self.source)
        self.assertFalse(self.calls())

    def test_untrusted_archive_paths_and_special_files_are_rejected(self):
        for name, kind in [('../outside', tarfile.REGTYPE), ('/outside', tarfile.REGTYPE),
                           ('fifo', tarfile.FIFOTYPE)]:
            stream = io.BytesIO()
            with tarfile.open(fileobj=stream, mode='w') as archive:
                member = tarfile.TarInfo(name)
                member.type = kind
                member.linkname = '/outside'
                archive.addfile(member)
            with self.assertRaises(ValueError):
                transfer_archive.Archive.decode(stream.getvalue())
            self.assertFalse(self.destination.exists())

    def test_download_requires_a_complete_tar_end_marker(self):
        archive = transfer_archive.Archive()
        archive.add('first', b'a')
        archive.add('second', b'b')
        encoded = archive.encode()
        with tarfile.open(fileobj=io.BytesIO(encoded), mode='r:') as reader:
            second = reader.getmember('second').offset
            end = reader.offset

        class Response:
            def call(self, *args):
                return {'structuredContent': {'base64': base64.b64encode(raw).decode()}}

        damaged = bytearray(encoded)
        damaged[second] ^= 1
        for label, raw in (('truncated', encoded[:second]), ('short footer', encoded[:end + 512]),
                           ('corrupt header', damaged)):
            destination = self.root / label
            with self.subTest(label=label):
                with self.assertRaises(ValueError):
                    transfer.download(Response(), 'box-1', '/workspace/data', destination)
                self.assertFalse(destination.exists())
        raw = encoded[:end + 1024]
        transfer.download(Response(), 'box-1', '/workspace/data', self.destination)
        self.assertEqual((self.destination / 'second').read_bytes(), b'b')

    def test_download_write_failure_can_retry_at_the_same_path(self):
        archive = transfer_archive.Archive()
        archive.add('first', b'a')
        archive.add('nested/second', b'b')
        open_file = os.open

        def fail_second(path, flags, *args, **kwargs):
            if path == 'second' and flags & os.O_CREAT:
                raise OSError(errno.ENOSPC, 'fixture disk is full')
            return open_file(path, flags, *args, **kwargs)

        before = set(self.root.iterdir())
        with patch.object(os, 'open', fail_second), self.assertRaises(OSError):
            archive.save(self.destination)
        self.assertEqual(set(self.root.iterdir()), before)
        archive.save(self.destination)
        self.assertEqual((self.destination / 'nested/second').read_bytes(), b'b')

    def test_download_never_replaces_a_directory_created_during_write(self):
        archive = transfer_archive.Archive()
        archive.add('one', b'a')
        open_file = os.open

        def create_destination(path, flags, *args, **kwargs):
            if path == 'one' and flags & os.O_CREAT:
                self.destination.mkdir(exist_ok=True)
            return open_file(path, flags, *args, **kwargs)

        before = set(self.root.iterdir())
        with patch.object(os, 'open', create_destination), self.assertRaises(FileExistsError):
            archive.save(self.destination)
        self.assertEqual(list(self.destination.iterdir()), [])
        self.assertEqual(set(self.root.iterdir()), before | {self.destination})

    def test_host_reads_multiple_frames_from_one_write(self):
        script = 'import os; os.write(1, b\'{"text":"abc"}\\n{"id":2}\\n\')'
        child = transfer_hosts.HostProcess([sys.executable, '-c', script], self.root)
        try:
            self.assertEqual(child.receive(), {'text': 'abc'})
            self.assertEqual(child.receive(), {'id': 2})
        finally:
            child.close()

    def test_group_signal_permission_errors_still_close_and_reap_the_child(self):
        for refused in (signal.SIGTERM, signal.SIGKILL):
            with self.subTest(signal=refused):
                host = transfer_hosts.HostProcess([sys.executable, '-c', ''], self.root)
                host.process.wait(timeout=5)

                def signal_group(pid, sig):
                    if sig == refused:
                        raise PermissionError(errno.EPERM, 'fixture signal denied')

                with patch.object(os, 'killpg', signal_group), patch.object(host.process, 'wait', wraps=host.process.wait) as wait:
                    host.close()
                    wait.assert_called()
                self.assertTrue(host.process.stdin.closed)
                self.assertTrue(host.process.stdout.closed)

    def test_file_transfer_preserves_single_file_landing_and_owner_permissions(self):
        single = self.source / 'start.sh'
        single.write_bytes(b'fixture')
        single.chmod(0o500)
        with self.client() as client:
            transfer.upload(client, 'box-1', single, '/workspace/start.sh')
            transfer.download(client, 'box-1', '/workspace/start.sh', self.destination)
        with tarfile.open(self.root / 'uploaded.tar') as archive:
            self.assertEqual([(member.name, member.mode) for member in archive], [('start.sh', 0o500)])
        downloaded = self.destination / 'start.sh'
        self.assertEqual(stat.S_IMODE(downloaded.stat().st_mode), 0o500)
        self.assertEqual(downloaded.read_bytes(), b'fixture')
        single.chmod(0o755)
        with tarfile.open(fileobj=io.BytesIO(transfer_archive.Archive.snapshot(self.source).encode())) as archive:
            self.assertTrue(archive.next().isdir())
            self.assertEqual(archive.getmember('start.sh').mode, 0o700)
            self.assertEqual(archive.getmember('binary.bin').mode, 0o600)

    def test_explicit_directory_permissions_on_upload_and_download(self):
        assets = self.source / 'assets'
        assets.mkdir()
        (assets / 'logo').write_bytes(b'logo')
        assets.chmod(0o555)
        self.source.chmod(0o555)
        with self.client() as client:
            transfer.upload(client, 'box-1', self.source, '/workspace/site')
        with tarfile.open(self.root / 'uploaded.tar') as archive:
            with self.subTest(direction='upload'):
                self.assertEqual([archive.getmember(p).mode for p in ('.', 'assets')], [0o500, 0o500])

        raw = io.BytesIO()
        with tarfile.open(fileobj=raw, mode='w') as archive:
            for name in ('.', 'assets'):
                directory = tarfile.TarInfo(name)
                directory.type, directory.mode = tarfile.DIRTYPE, 0o555
                archive.addfile(directory)
            logo = tarfile.TarInfo('assets/images/logo')
            logo.size = 4
            archive.addfile(logo, io.BytesIO(b'logo'))
        (self.root / 'uploaded.tar').write_bytes(raw.getvalue())
        with self.client() as client:
            transfer.download(client, 'box-1', '/workspace/site/.', self.destination)
        self.assertEqual((self.destination / 'assets/images/logo').read_bytes(), b'logo')
        for path, mode in (('.', 0o500), ('assets', 0o500), ('assets/images', 0o700)):
            with self.subTest(download=path):
                self.assertEqual(stat.S_IMODE((self.destination / path).stat().st_mode), mode)

    def test_download_reports_when_published_files_no_longer_match_requested_path(self):
        parent = self.root / 'parent'
        parent.mkdir()
        moved = self.root / 'moved'
        destination = parent / 'download'
        archive = transfer_archive.Archive()
        archive.add('report', b'fixture')
        publish = transfer_archive._publish_directory

        def move_and_publish(*args):
            parent.rename(moved)
            parent.mkdir()
            publish(*args)

        with patch.object(transfer_archive, '_publish_directory', move_and_publish):
            with self.assertRaisesRegex(ValueError, 'written.*requested path'):
                archive.save(destination)
        self.assertFalse(destination.exists())
        self.assertEqual((moved / 'download/report').read_bytes(), b'fixture')

    def test_archive_boundaries_are_checked_before_filesystem_writes(self):
        for names in [('same', 'same'), ('parent', 'parent/file'), ('parent/file', 'parent')]:
            stream = io.BytesIO()
            with tarfile.open(fileobj=stream, mode='w') as archive:
                for name in names:
                    archive.addfile(tarfile.TarInfo(name))
            with self.assertRaises(ValueError):
                transfer_archive.Archive.decode(stream.getvalue())
        for name in ('bad\\name', '', 'bad\nname'):
            with self.assertRaises(ValueError):
                transfer_archive.Archive().add(name, b'x')
        with self.assertRaises(ValueError):
            transfer_archive.Archive().add('.', b'not a directory')
        link = ('alias', transfer_archive.SymbolicLink('target'))
        child = ('alias/file', b'fixture')
        for first, second in [(link, child), (child, link)]:
            archive = transfer_archive.Archive()
            archive.add(*first)
            with self.assertRaisesRegex(ValueError, 'conflict'):
                archive.add(*second)
        with self.assertRaises(ValueError):
            transfer_archive.Archive.decode(b'truncated')

    def test_iter_tar_chunks_matches_snapshot_encode_and_respects_bounds(self):
        (self.source / '.hidden').write_bytes(b'secret-fixture')
        (self.source / 'alias').symlink_to('.hidden')
        custom_dir = self.source / 'restricted'
        custom_dir.mkdir()
        custom_dir.chmod(0o700)
        custom_file = custom_dir / 'script.sh'
        custom_file.write_bytes(b'#!/bin/sh\necho hi\n')
        custom_file.chmod(0o500)
        single = self.root / 'single.bin'
        single.write_bytes(b'single-file-payload-' * 600)
        single.chmod(0o500)

        for target in (self.source, single):
            expected = transfer_archive.Archive.snapshot(target).encode()
            for chunk_size in (512, 4096, 65536):
                with self.subTest(target=target.name, chunk_size=chunk_size):
                    with patch.object(tempfile, 'TemporaryFile', side_effect=AssertionError('temp file forbidden')), \
                            patch.object(tempfile, 'NamedTemporaryFile', side_effect=AssertionError('temp file forbidden')), \
                            patch.object(tempfile, 'mkstemp', side_effect=AssertionError('temp file forbidden')), \
                            patch.object(tempfile, 'mkdtemp', side_effect=AssertionError('temp dir forbidden')):
                        chunks = list(transfer_archive.iter_tar_chunks(target, chunk_size=chunk_size))
                    self.assertTrue(chunks)
                    self.assertTrue(all(len(chunk) == chunk_size for chunk in chunks[:-1]))
                    self.assertTrue(0 < len(chunks[-1]) <= chunk_size)
                    self.assertEqual(b''.join(chunks), expected)

        for invalid in (0, -1, 1.5, '1024', True, False):
            with self.subTest(invalid_chunk_size=invalid), self.assertRaises(ValueError):
                list(transfer_archive.iter_tar_chunks(single, chunk_size=invalid))
            with self.subTest(invalid_max_bytes=invalid), self.assertRaises(ValueError):
                list(transfer_archive.iter_tar_chunks(single, max_bytes=invalid))

        expected_single = transfer_archive.Archive.snapshot(single).encode()
        with self.assertRaisesRegex(ValueError, 'exceeds'):
            list(transfer_archive.iter_tar_chunks(single, chunk_size=4096, max_bytes=len(expected_single) - 1))
        self.assertEqual(
            b''.join(transfer_archive.iter_tar_chunks(single, chunk_size=4096, max_bytes=len(expected_single))),
            expected_single,
        )

    def test_streaming_chunked_upload_supports_over_8mib_and_server_chunk_sizes(self):
        big_dir = self.root / 'big-src'
        big_dir.mkdir()
        big_file = big_dir / 'large.bin'
        with big_file.open('wb') as stream:
            stream.write(b'HEAD' * 1024)
            stream.seek(9 * 1024 * 1024)
            stream.write(b'TAIL' * 31)
        big_size = big_file.stat().st_size
        self.assertGreater(big_size, 8 * 1024 * 1024)

        with self.client() as client:
            result = transfer.upload(client, 'box-1', big_dir, '/workspace/big')
        self.assertEqual(result['status'], 'completed')

        ops = self.call_ops()
        self.assertEqual(ops[:2], [('list_api_endpoints', None), ('write_api_endpoint', 'createFileUpload')])
        self.assertEqual(ops[-1], ('write_api_endpoint', 'completeFileUpload'))
        append_calls = [
            c['arguments']['arguments']
            for c in self.calls()
            if c['tool'] == 'write_api_endpoint' and c['arguments'].get('operationId') == 'appendFileUploadChunk'
        ]
        self.assertGreaterEqual(len(append_calls), 9)
        expected_offset = 0
        for index, args in enumerate(append_calls):
            self.assertEqual(args['Upload-Offset'], expected_offset)
            raw_chunk = base64.b64decode(args['body_base64'], validate=True)
            self.assertLessEqual(len(raw_chunk), transfer_archive.DEFAULT_CHUNK_SIZE)
            if index < len(append_calls) - 1:
                self.assertEqual(len(raw_chunk), transfer_archive.DEFAULT_CHUNK_SIZE)
            expected_offset += len(raw_chunk)
        complete_args = self.calls()[-1]['arguments']['arguments']
        self.assertEqual(complete_args['body']['total_bytes'], expected_offset)

        decoded = transfer_archive.Archive.decode((self.root / 'uploaded.tar').read_bytes())
        self.assertEqual(decoded.files['large.bin'], big_file.read_bytes())

        # Test server-supplied chunk_size_bytes (< 1 MiB, > 1 MiB capped to 1 MiB, and text-only ack).
        medium_dir = self.root / 'medium-src'
        medium_dir.mkdir()
        medium_file = medium_dir / 'medium.bin'
        medium_file.write_bytes(b'M' * (1_500_000))
        for fault_name, expected_first_chunk in (
            ('chunk-size-256k', 256 * 1024),
            ('chunk-size-2m', transfer_archive.DEFAULT_CHUNK_SIZE),
            ('append-text-only', transfer_archive.DEFAULT_CHUNK_SIZE),
        ):
            with self.subTest(fault=fault_name):
                (self.root / 'calls.jsonl').unlink(missing_ok=True)
                (self.root / 'uploaded.tar').unlink(missing_ok=True)
                self.fault(fault_name)
                with self.client() as client:
                    transfer.upload(client, 'box-1', medium_dir, '/workspace/medium')
                chunks = [
                    base64.b64decode(c['arguments']['arguments']['body_base64'], validate=True)
                    for c in self.calls()
                    if c['tool'] == 'write_api_endpoint' and c['arguments'].get('operationId') == 'appendFileUploadChunk'
                ]
                self.assertGreater(len(chunks), 1)
                self.assertTrue(all(len(chunk) == expected_first_chunk for chunk in chunks[:-1]))
                self.assertEqual(
                    transfer_archive.Archive.decode((self.root / 'uploaded.tar').read_bytes()).files['medium.bin'],
                    medium_file.read_bytes(),
                )

        # Invalid chunk_size_bytes triggers cancelFileUpload and never completes or falls back.
        for bad_fault in ('chunk-size-0', 'chunk-size-bool'):
            with self.subTest(fault=bad_fault):
                (self.root / 'calls.jsonl').unlink(missing_ok=True)
                self.fault(bad_fault)
                with self.client() as client, self.assertRaisesRegex(transfer_hosts.TransferError, 'chunk_size_bytes'):
                    transfer.upload(client, 'box-1', medium_dir, '/workspace/medium')
                self.assertEqual(
                    self.call_ops(),
                    [
                        ('list_api_endpoints', None),
                        ('write_api_endpoint', 'createFileUpload'),
                        ('write_api_endpoint', 'cancelFileUpload'),
                    ],
                )

    def test_upload_offset_mismatch_or_malformed_ack_cancels_without_fallback(self):
        self.fault('offset-mismatch')
        with self.client() as client, self.assertRaisesRegex(transfer_hosts.TransferError, 'upload_offset'):
            transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
        self.assertEqual(
            self.call_ops(),
            [
                ('list_api_endpoints', None),
                ('write_api_endpoint', 'createFileUpload'),
                ('write_api_endpoint', 'appendFileUploadChunk'),
                ('write_api_endpoint', 'cancelFileUpload'),
            ],
        )

        for ack_reply in (
            {'structuredContent': {'upload_offset': True}, 'isError': False},
            {'structuredContent': {'upload_offset': '123'}, 'isError': False},
            {'structuredContent': {}, 'isError': False},
            {'content': [{'type': 'text', 'text': 'not-json'}], 'isError': False},
        ):
            recorded = []

            class MockClient:
                def call(self, tool, arguments):
                    op = arguments.get('operationId') if tool == 'write_api_endpoint' else tool
                    recorded.append(op)
                    if op == 'list_api_endpoints':
                        return {'structuredContent': {'endpoints': [{'operationId': 'createFileUpload'}]}, 'isError': False}
                    if op == 'createFileUpload':
                        return {'structuredContent': {'upload_id': 'u-1', 'chunk_size_bytes': 1048576}, 'isError': False}
                    if op == 'appendFileUploadChunk':
                        return ack_reply
                    if op == 'cancelFileUpload':
                        return {'content': [{'type': 'text', 'text': 'HTTP 204'}], 'isError': False}
                    raise AssertionError(f'Unexpected call: {tool} {arguments}')

            with self.subTest(ack_reply=ack_reply), self.assertRaises(transfer_hosts.TransferError):
                transfer.upload(MockClient(), 'box-1', self.source, '/workspace/fresh')
            self.assertEqual(
                recorded,
                ['list_api_endpoints', 'createFileUpload', 'appendFileUploadChunk', 'cancelFileUpload'],
            )

    def test_iter_tar_chunks_aborts_on_toctou_size_change_and_inode_replacement(self):
        target = self.root / 'mutating.bin'
        target.write_bytes(b'A' * 4096)
        real_read = os.read
        mutated = False

        def mutate_during_read(fd, size):
            nonlocal mutated
            data = real_read(fd, size)
            if not mutated and data.startswith(b'AAAA'):
                mutated = True
                with target.open('ab') as stream:
                    stream.write(b'EXTRA')
            return data

        with patch.object(os, 'read', mutate_during_read), \
                self.assertRaisesRegex(ValueError, '^Source changed while being read$'):
            list(transfer_archive.iter_tar_chunks(target, chunk_size=1024))

        # Replace file between pass-1 and pass-2 with a different inode but identical size and timestamps.
        swap_dir = self.root / 'swap-dir'
        swap_dir.mkdir()
        swap_file = swap_dir / 'same.bin'
        swap_file.write_bytes(b'X' * 2048)
        real_open_relative = transfer_archive._open_relative_file
        swapped = False

        def swap_inode(source_path, single_file, rel_name):
            nonlocal swapped
            if not swapped and rel_name == 'same.bin':
                swapped = True
                st = swap_file.stat()
                replacement = swap_dir / 'same.bin.new'
                replacement.write_bytes(b'Y' * st.st_size)
                os.utime(replacement, ns=(st.st_atime_ns, st.st_mtime_ns))
                replacement.replace(swap_file)
                self.assertNotEqual(swap_file.stat().st_ino, st.st_ino)
            return real_open_relative(source_path, single_file, rel_name)

        with patch.object(transfer_archive, '_open_relative_file', swap_inode), \
                self.assertRaisesRegex(ValueError, '^Source changed while being read$'):
            list(transfer_archive.iter_tar_chunks(swap_dir, chunk_size=1024))

    def test_upload_aborts_on_toctou_and_cancels_without_fallback(self):
        toctou_file = self.root / 'toctou.bin'
        toctou_file.write_bytes(b'B' * 4096)
        real_read = os.read
        mutated = False

        def mutate_during_upload(fd, size):
            nonlocal mutated
            data = real_read(fd, size)
            if not mutated and data.startswith(b'BBBB'):
                mutated = True
                with toctou_file.open('ab') as stream:
                    stream.write(b'CHANGED')
            return data

        with patch.object(os, 'read', mutate_during_upload), self.client() as client:
            with self.assertRaisesRegex(ValueError, '^Source changed while being read$'):
                transfer.upload(client, 'box-1', toctou_file, '/workspace/toctou.bin')
        self.assertEqual(
            self.call_ops(),
            [
                ('list_api_endpoints', None),
                ('write_api_endpoint', 'createFileUpload'),
                ('write_api_endpoint', 'cancelFileUpload'),
            ],
        )

    def test_unavailable_chunk_upload_falls_back_to_legacy_without_cancel(self):
        for fault_name in (
            '501',
            'unknown-op',
            '501-text',
            '501-json-text',
            '501-top-code-structured',
            '501-top-code-text',
        ):
            with self.subTest(fault=fault_name):
                (self.root / 'calls.jsonl').unlink(missing_ok=True)
                (self.root / 'uploaded.tar').unlink(missing_ok=True)
                self.fault(fault_name)
                with self.client() as client:
                    result = transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
                self.assertEqual(result['status'], 'completed')
                self.assertEqual(
                    self.call_ops(),
                    [('list_api_endpoints', None), ('write_api_endpoint', 'createFileUpload'), ('uploadFiles', None)],
                )
                self.assertEqual(
                    transfer_archive.Archive.decode((self.root / 'uploaded.tar').read_bytes()).tree(),
                    transfer_archive.Archive.snapshot(self.source).tree(),
                )

    def test_upload_never_falls_back_on_refusal_or_post_first_chunk_failure(self):
        for fault_name in ('403', '404', '409', '429'):
            with self.subTest(create_fault=fault_name):
                (self.root / 'calls.jsonl').unlink(missing_ok=True)
                self.fault(fault_name)
                with self.client() as client, self.assertRaises(transfer_hosts.TransferError) as error:
                    transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
                self.assertNotIn('private detail', str(error.exception))
                self.assertEqual(self.call_ops(), [('list_api_endpoints', None), ('write_api_endpoint', 'createFileUpload')])

        multi_dir = self.root / 'multi-chunk'
        multi_dir.mkdir()
        (multi_dir / 'two-chunks.bin').write_bytes(b'C' * (1_200_000))
        for fault_name in ('append2-501', 'append2-409', 'append2-500'):
            with self.subTest(append2_fault=fault_name):
                (self.root / 'calls.jsonl').unlink(missing_ok=True)
                self.fault(fault_name)
                with self.client() as client, self.assertRaises(transfer_hosts.TransferError):
                    transfer.upload(client, 'box-1', multi_dir, '/workspace/multi')
                self.assertEqual(
                    self.call_ops(),
                    [
                        ('list_api_endpoints', None),
                        ('write_api_endpoint', 'createFileUpload'),
                        ('write_api_endpoint', 'appendFileUploadChunk'),
                        ('write_api_endpoint', 'appendFileUploadChunk'),
                        ('write_api_endpoint', 'cancelFileUpload'),
                    ],
                )

    def test_upload_validates_local_source_before_session_and_handles_cancel_or_complete_failures(self):
        missing = self.root / 'does-not-exist'
        with self.client() as client, self.assertRaises(FileNotFoundError):
            transfer.upload(client, 'box-1', missing, '/workspace/missing')
        self.assertEqual(self.calls(), [])

        fifo_path = self.root / 'named.pipe'
        os.mkfifo(fifo_path)
        with self.client() as client, self.assertRaisesRegex(ValueError, 'regular files, directories and symbolic links'):
            transfer.upload(client, 'box-1', fifo_path, '/workspace/pipe')
        self.assertEqual(self.calls(), [])

        nested_fifo_dir = self.root / 'dir-with-fifo'
        nested = nested_fifo_dir / 'sub'
        nested.mkdir(parents=True)
        (nested / 'ok.txt').write_text('hello')
        os.mkfifo(nested / 'pipe')
        with self.client() as client, self.assertRaisesRegex(ValueError, 'regular files, directories and symbolic links'):
            transfer.upload(client, 'box-1', nested_fifo_dir, '/workspace/dir-with-fifo')
        self.assertEqual(self.calls(), [])

        # cancelFileUpload failure must not mask the original upload exception.
        self.fault('offset-mismatch-cancel-fail')
        with self.client() as client, self.assertRaisesRegex(transfer_hosts.TransferError, 'upload_offset'):
            transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
        self.assertEqual(
            self.call_ops(),
            [
                ('list_api_endpoints', None),
                ('write_api_endpoint', 'createFileUpload'),
                ('write_api_endpoint', 'appendFileUploadChunk'),
                ('write_api_endpoint', 'cancelFileUpload'),
            ],
        )

        # completeFileUpload failure must not cancel or fall back to uploadFiles.
        for fault_name in ('complete-fail', 'complete-202'):
            with self.subTest(complete_fault=fault_name):
                (self.root / 'calls.jsonl').unlink(missing_ok=True)
                self.fault(fault_name)
                with self.client() as client, self.assertRaises(transfer_hosts.TransferError):
                    transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
                self.assertEqual(
                    self.call_ops(),
                    [
                        ('list_api_endpoints', None),
                        ('write_api_endpoint', 'createFileUpload'),
                        ('write_api_endpoint', 'appendFileUploadChunk'),
                        ('write_api_endpoint', 'completeFileUpload'),
                    ],
                )

    def test_tool_result_top_level_code_priority_and_unhashable_code(self):
        for detail in ({'code': ['unexpected']}, {'error': {'code': ['unexpected']}}):
            for reply in (
                {'structuredContent': detail},
                {'content': [{'type': 'text', 'text': json.dumps(detail)}]},
            ):
                with self.subTest(reply=reply), self.assertRaisesRegex(
                    transfer_hosts.TransferError, 'completion is unknown'
                ):
                    transfer_hosts.tool_result('write_api_endpoint', {'isError': True, **reply})

        not_found = {'statusCode': 404, 'code': 'upload_not_found', 'message': 'private detail'}
        for reply in (
            {'structuredContent': not_found},
            {'content': [{'type': 'text', 'text': json.dumps(not_found)}]},
        ):
            with self.subTest(not_found_reply=reply), self.assertRaisesRegex(
                transfer_hosts.TransferError, 'Upload session not found or expired'
            ) as error:
                transfer_hosts.tool_result('write_api_endpoint', {'isError': True, **reply})
            self.assertNotIn('private detail', str(error.exception))

    def test_iter_tar_chunks_keeps_stream_sink_buffer_bounded(self):
        large = self.root / 'stream-bounded.bin'
        total_size = 2 * 1024 * 1024 + 34567
        with large.open('wb') as stream:
            stream.write(b'S' * 4096)
            stream.seek(1024 * 1024)
            stream.write(b'M' * 4096)
            stream.seek(total_size - 4096)
            stream.write(b'E' * 4096)
        expected_bytes = large.read_bytes()

        original_write = transfer_archive._StreamSink.write
        for chunk_size in (262144, transfer_archive.DEFAULT_CHUNK_SIZE):
            peak_buf = 0
            chunk_count = 0
            out_tar = self.root / f'streamed-{chunk_size}.tar'

            def tracking_write(sink_self, data):
                nonlocal peak_buf
                written = original_write(sink_self, data)
                if len(sink_self.buf) > peak_buf:
                    peak_buf = len(sink_self.buf)
                return written

            with self.subTest(chunk_size=chunk_size), \
                    patch.object(transfer_archive._StreamSink, 'write', tracking_write):
                with out_tar.open('wb') as output:
                    for chunk in transfer_archive.iter_tar_chunks(large, chunk_size=chunk_size):
                        self.assertTrue(0 < len(chunk) <= chunk_size)
                        output.write(chunk)
                        chunk_count += 1
            self.assertGreater(chunk_count, 2)
            self.assertLessEqual(peak_buf, chunk_size + transfer_archive.STREAM_READ_SIZE)
            decoded = transfer_archive.Archive.decode(out_tar.read_bytes())
            self.assertEqual(decoded.files[large.name], expected_bytes)

    def test_upload_discovers_create_file_upload_before_write_and_preserves_oauth_403(self):
        # Older server omits createFileUpload from list_api_endpoints and would reject it with OAuth 403.
        for fault_name in ('legacy-oauth', 'catalog-unrelated-op'):
            with self.subTest(catalog_fault=fault_name):
                (self.root / 'calls.jsonl').unlink(missing_ok=True)
                (self.root / 'uploaded.tar').unlink(missing_ok=True)
                self.fault(fault_name)
                with self.client() as client:
                    result = transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
                self.assertEqual(result['status'], 'completed')
                self.assertEqual(
                    self.call_ops(),
                    [('list_api_endpoints', None), ('uploadFiles', None)],
                )
                self.assertEqual(
                    transfer_archive.Archive.decode((self.root / 'uploaded.tar').read_bytes()).tree(),
                    transfer_archive.Archive.snapshot(self.source).tree(),
                )

        # Server that lists createFileUpload but refuses it with OAuth 403 must keep the refusal without fallback.
        (self.root / 'calls.jsonl').unlink(missing_ok=True)
        (self.root / 'uploaded.tar').unlink(missing_ok=True)
        self.fault('oauth-403')
        with self.client() as client, self.assertRaisesRegex(
            transfer_hosts.TransferError, r'Server refused the upload \(HTTP 403\)'
        ) as error:
            transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
        self.assertNotIn('needs an API key', str(error.exception))
        self.assertEqual(
            self.call_ops(),
            [('list_api_endpoints', None), ('write_api_endpoint', 'createFileUpload')],
        )
        self.assertFalse((self.root / 'uploaded.tar').exists())

        # Text-only list_api_endpoints response still enables chunked upload.
        (self.root / 'calls.jsonl').unlink(missing_ok=True)
        (self.root / 'uploaded.tar').unlink(missing_ok=True)
        self.fault('catalog-text-only')
        with self.client() as client:
            result = transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
        self.assertEqual(result['status'], 'completed')
        self.assertEqual(
            self.call_ops(),
            [
                ('list_api_endpoints', None),
                ('write_api_endpoint', 'createFileUpload'),
                ('write_api_endpoint', 'appendFileUploadChunk'),
                ('write_api_endpoint', 'completeFileUpload'),
            ],
        )

        # Malformed or refused list_api_endpoints fails without calling createFileUpload or uploadFiles.
        for fault_name in ('catalog-malformed', 'catalog-403'):
            with self.subTest(discovery_error=fault_name):
                (self.root / 'calls.jsonl').unlink(missing_ok=True)
                self.fault(fault_name)
                with self.client() as client, self.assertRaises(transfer_hosts.TransferError) as error:
                    transfer.upload(client, 'box-1', self.source, '/workspace/fresh')
                self.assertNotIn('private detail', str(error.exception))
                self.assertEqual(self.call_ops(), [('list_api_endpoints', None)])


if __name__ == '__main__':
    unittest.main()
