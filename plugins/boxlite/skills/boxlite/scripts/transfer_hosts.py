"""Hand file-tool data to installed hosts over local pipes; hosts own MCP and authentication."""
from contextlib import suppress
import json
import os
from pathlib import Path
import re
import select
import signal
import subprocess
import time

TIMEOUT = 180


class TransferError(Exception):
    pass


def file_error_message(name, result):
    content = result.get('content')
    item = content[0] if isinstance(content, list) and len(content) == 1 else None
    text = item.get('text') if isinstance(item, dict) and item.get('type') == 'text' else None
    detail = result.get('structuredContent')
    if detail is None and isinstance(text, str) and text.lstrip().startswith('{'):
        with suppress(ValueError, RecursionError):
            detail = json.loads(text)
    detail = detail if isinstance(detail, dict) else {}
    if detail.get('statusCode') == 403 or text == 'HTTP 403':
        if name == 'downloadFiles':
            return 'Server refused the download (HTTP 403). Check connection permissions. BoxLite Cloud requires write:boxes'
        return 'Server refused the upload (HTTP 403). Check permissions for the selected connection'
    error = detail.get('error')
    code = error.get('code') if isinstance(error, dict) else None
    if text == 'Invalid value for path argument box_id':
        return 'Invalid Box ID. Check the selected Box ID'
    if code == 'invalid_argument':
        return 'Invalid transfer arguments. Check the remote path'
    if code == 'not_found' or detail.get('statusCode') == 404 or text == 'HTTP 404':
        return 'Resource not found. Check the Box ID and remote path'
    if code == 'invalid_state':
        return 'Transfer unavailable in the current Box state. Check the Box status'
    if name == 'downloadFiles' and isinstance(text, str) and re.fullmatch(
            r'GET /\S+ returned more than 8388608 bytes|Response of [0-9]+ bytes exceeds the 8388608-byte limit', text):
        return 'Download exceeds the 8 MiB limit. Select fewer or smaller files'
    return 'MCP tool failed; completion is unknown'


def tool_result(name, value):
    if isinstance(value, dict) and value.get('isError') is True:
        raise TransferError(file_error_message(name, value))
    if not isinstance(value, dict) or value.get('isError'):
        raise TransferError('MCP tool failed; completion is unknown')
    return value


def installed_connector_id():
    # Marketplace adds this descriptor at installation. The working directory
    # belongs to the project whose files we are about to send.
    descriptor = Path(__file__).resolve().parents[3] / '.app.json'
    try:
        owner = json.loads(descriptor.read_text(encoding='utf-8'))['apps']['boxlite']['id']
    except (OSError, ValueError, KeyError, TypeError, RecursionError):
        owner = None
    if not isinstance(owner, str) or not owner.strip():
        raise TransferError('Cannot verify the installed BoxLite Marketplace connector')
    return owner


def catalog_tools(entry):
    if not isinstance(entry, dict) or not isinstance(entry.get('name'), str) or not entry['name']:
        raise TransferError('Invalid Codex server entry')
    tools = entry.get('tools')
    if entry.get('toolsError') is not None or not isinstance(tools, dict):
        raise TransferError('Codex tool discovery failed')
    for key, tool in tools.items():
        if not key or not isinstance(tool, dict) or tool.get('name') != key:
            raise TransferError('Invalid Codex tool name')
    return tools


class HostProcess:
    """Own one child process group and deadline-limited JSON-lines I/O."""
    def __init__(self, command, cwd):
        self.process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        stderr=subprocess.DEVNULL, start_new_session=True, cwd=cwd)
        self.buffer = bytearray()
        os.set_blocking(self.process.stdin.fileno(), False)
        self.deadline = time.monotonic() + TIMEOUT

    def close(self):
        try:
            try:
                # Some hosts return EPERM for an exited process that has not been reaped.
                with suppress(ProcessLookupError, PermissionError):
                    os.killpg(self.process.pid, signal.SIGTERM)
                with suppress(subprocess.TimeoutExpired):
                    self.process.wait(timeout=5)
            finally:
                # Leader exit does not imply descendant exit.
                try:
                    with suppress(ProcessLookupError, PermissionError):
                        os.killpg(self.process.pid, signal.SIGKILL)
                finally:
                    self.process.wait(timeout=5)
        finally:
            try:
                self.process.stdin.close()
            finally:
                self.process.stdout.close()

    def remaining(self):
        remaining = self.deadline - time.monotonic()
        if remaining <= 0:
            raise TransferError('Host timed out; completion is unknown')
        return remaining

    def send(self, value):
        data = memoryview((json.dumps(value) + '\n').encode())
        while data:
            if not select.select([], [self.process.stdin], [], self.remaining())[1]:
                raise TransferError('Host timed out accepting arguments; completion is unknown')
            try:
                size = os.write(self.process.stdin.fileno(), data[:65536])
            except BlockingIOError:
                continue
            except BrokenPipeError:
                raise TransferError('Host stopped accepting arguments; completion is unknown') from None
            data = data[size:]

    def receive(self):
        self.remaining()
        newline = self.buffer.find(b'\n')
        while newline < 0:
            if not select.select([self.process.stdout], [], [], self.remaining())[0]:
                raise TransferError('Host timed out returning a result; completion is unknown')
            chunk = os.read(self.process.stdout.fileno(), 65536)
            if not chunk:
                raise TransferError('Host stopped before returning the tool result; completion is unknown')
            start = len(self.buffer)
            self.buffer.extend(chunk)
            newline = self.buffer.find(b'\n', start)
        line = self.buffer[:newline]
        del self.buffer[:newline + 1]
        try:
            value = json.loads(line)
        except ValueError:
            raise TransferError('Host returned malformed JSON') from None
        if not isinstance(value, dict):
            raise TransferError('Host returned an invalid message')
        return value


class CodexHost:
    def __init__(self, server, cwd=None):
        if not server:
            raise TransferError('Select an existing Codex MCP connection explicitly')
        self.server = server
        self.cwd = str(Path(cwd or Path.cwd()).absolute())
        self.channel = None
        self.sequence = 0

    def __enter__(self):
        try:
            self.channel = HostProcess(['codex', 'app-server', '--stdio'], self.cwd)
            self.request('initialize', {'clientInfo': {'name': 'boxlite-file-transfer', 'version': '0.2.0'},
                                        'capabilities': {'experimentalApi': True}})
            self.channel.send({'method': 'initialized'})
            result = self.request('thread/start', {'cwd': self.cwd, 'ephemeral': True,
                                                  'approvalPolicy': 'on-request', 'sandbox': 'read-only'})
            self.thread = result['thread']['id']
            return self
        except BaseException:
            self.__exit__()
            raise

    def __exit__(self, *error):
        if self.channel:
            self.channel.close()

    def request(self, method, params, *, deadline=None):
        self.sequence += 1
        self.channel.deadline = time.monotonic() + TIMEOUT if deadline is None else deadline
        self.channel.send({'id': self.sequence, 'method': method, 'params': params})
        while True:
            value = self.channel.receive()
            if 'method' in value and 'id' in value:
                self.channel.send({'id': value['id'], 'error': {'code': -32601,
                                   'message': 'Complete interactive approval in the host'}})
                raise TransferError('Codex requested interaction; complete it in the host before trying again')
            if value.get('id') != self.sequence:
                continue
            if 'error' in value or 'result' not in value:
                raise TransferError(f'Codex request {method} failed; check the selected connection and host version')
            return value['result']

    def catalog_entries(self):
        params = {'threadId': self.thread, 'serverName': self.server}
        deadline = time.monotonic() + TIMEOUT
        seen = set()
        while True:
            page = self.request('mcpServerStatus/list', params, deadline=deadline)
            if not isinstance(page, dict) or not isinstance(page.get('data'), list) or 'nextCursor' not in page:
                raise TransferError('Invalid Codex catalog page')
            yield from page['data']
            cursor = page['nextCursor']
            if cursor is None:
                break
            if not isinstance(cursor, str) or not cursor or cursor in seen:
                raise TransferError('Invalid Codex catalog cursor')
            seen.add(cursor)
            params['cursor'] = cursor
        if time.monotonic() >= deadline:
            raise TransferError('Codex tool discovery timed out')

    def call(self, name, arguments):
        owner = installed_connector_id() if self.server == 'codex_apps' else None
        wire_name = f'boxlite.{name}' if owner else name
        registration = None
        # A later page can invalidate an earlier match. Never dispatch inside the loop.
        for entry in self.catalog_entries():
            tools = catalog_tools(entry)
            if entry['name'] != self.server:
                continue
            if registration is not None or wire_name not in tools:
                raise TransferError(f'Cannot uniquely identify {name} on the selected Codex server')
            if owner:
                meta = tools[wire_name].get('_meta')
                if (not isinstance(meta, dict) or meta.get('connector_id') != owner
                        or meta.get('connectorId', owner) != owner):
                    raise TransferError('Cannot verify the BoxLite tool owner')
            registration = entry
        if registration is None:
            raise TransferError(f'Cannot find {name} on the selected Codex server')
        params = {'threadId': self.thread, 'server': self.server, 'tool': wire_name, 'arguments': arguments}
        environment = registration.get('environmentId')
        if environment is not None:
            if not isinstance(environment, str) or not environment:
                raise TransferError('Invalid Codex registration')
            params['environmentId'] = environment
        result = self.request('mcpServer/tool/call', params)
        return tool_result(name, result)
