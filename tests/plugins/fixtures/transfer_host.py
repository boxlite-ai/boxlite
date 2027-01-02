#!/usr/bin/env python3
"""Recording host-protocol peer, never used as native-client or production evidence."""
import base64
import json
from pathlib import Path
import sys
import time

root = Path(sys.argv[0]).parent
fault = (root / 'fault').read_text() if (root / 'fault').exists() else ''
shared = (root / 'marketplace').exists()
server = 'codex_apps' if shared else 'chosen-server'
prefix = 'boxlite.' if shared else ''
names = [prefix + name for name in ('uploadFiles', 'downloadFiles')]
if Path(sys.argv[0]).name == 'claude':
    (root / 'claude-launch.json').touch()
    sys.exit(1)


def emit(value):
    print(json.dumps(value), flush=True)


def catalog(params):
    assert params['threadId'] == 'fixture-thread' and params['serverName'] == server
    if fault == 'timeout':
        time.sleep(10)
    if (root / 'pages.json').exists():
        pages = json.loads((root / 'pages.json').read_text())
        return pages[params.get('cursor') or 'first']
    tools = {name: {'name': name, '_meta': {'connector_id': 'fixture-owner'}} for name in names}
    return {'data': [{'name': server, 'tools': tools}], 'nextCursor': None}


def execute(name, arguments):
    if fault in ('forbidden', 'oversize'):
        text = 'HTTP 403' if fault == 'forbidden' else 'GET /private returned more than 8388608 bytes'
        return {'isError': True, 'content': [{'type': 'text', 'text': text}]}
    if name == 'uploadFiles':
        (root / 'uploaded.tar').write_bytes(base64.b64decode(arguments['body_base64'], validate=True))
        return {'content': [{'type': 'text', 'text': 'HTTP 204'}], 'isError': False}
    return {'structuredContent': {'base64': base64.b64encode((root / 'uploaded.tar').read_bytes()).decode()},
            'content': [{'type': 'text', 'text': 'display truncated by host'}], 'isError': False}


for line in sys.stdin:
    message = json.loads(line)
    if 'id' not in message:
        continue
    method = message.get('method')
    if method == 'initialize':
        result = {}
    elif method == 'thread/start':
        assert message['params']['ephemeral'] is True
        result = {'thread': {'id': 'fixture-thread'}}
    elif method == 'mcpServerStatus/list':
        if fault == 'catalog-error':
            emit({'id': message['id'], 'error': {'code': -32001, 'message': 'private detail'}})
            continue
        result = catalog(message['params'])
    elif method == 'mcpServer/tool/call':
        params = message['params']
        assert params['threadId'] == 'fixture-thread' and params['server'] == server
        with (root / 'calls.jsonl').open('a') as output:
            output.write(json.dumps(params) + '\n')
        if params['tool'] not in names:
            with (root / 'rejected.jsonl').open('a') as output:
                output.write(json.dumps([params['tool'], -32001]) + '\n')
            emit({'id': message['id'], 'error': {'code': -32001, 'message': 'Unknown tool'}})
            continue
        if fault == 'eof':
            sys.exit(0)
        if fault == 'json':
            print('bad JSON', flush=True)
            continue
        if fault == 'error':
            emit({'id': message['id'], 'error': {'code': -32601}})
            continue
        if fault == 'interaction':
            emit({'id': 'approval', 'method': 'tool/requestUserInput', 'params': {}})
            continue
        result = execute(params['tool'][len(prefix):], params['arguments'])
        if fault == 'empty-ack':
            result = {}
    else:
        continue
    emit({'id': message['id'], 'result': result})
