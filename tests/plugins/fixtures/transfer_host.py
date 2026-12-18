#!/usr/bin/env python3
"""Recording host-protocol peer, never used as native-client or production evidence."""
import base64
import json
from pathlib import Path
import sys

root = Path(sys.argv[0]).parent
fault = (root / 'fault').read_text() if (root / 'fault').exists() else ''
if Path(sys.argv[0]).name == 'claude':
    (root / 'claude-launch.json').touch()
    sys.exit(1)


def emit(value):
    print(json.dumps(value), flush=True)


def execute(name, arguments):
    with (root / 'calls.jsonl').open('a') as output:
        output.write(json.dumps({'tool': name, 'arguments': arguments}) + '\n')
    if name == 'list_api_endpoints':
        assert arguments == {'search': 'createFileUpload'}
        if fault in ('legacy-oauth', 'catalog-unrelated-op'):
            endpoints = (
                [{'operationId': 'uploadFiles', 'method': 'put', 'path': '/api/v1/boxes/{box_id}/files',
                  'invocationTool': 'write_api_endpoint'}]
                if fault == 'catalog-unrelated-op'
                else []
            )
            payload = {'endpoints': endpoints}
            return {'structuredContent': payload, 'content': [{'type': 'text', 'text': json.dumps(payload)}], 'isError': False}
        if fault == 'catalog-text-only':
            payload = {'endpoints': [{'operationId': 'createFileUpload', 'method': 'post',
                                      'path': '/api/v1/boxes/{box_id}/file-uploads', 'invocationTool': 'write_api_endpoint'}]}
            return {'content': [{'type': 'text', 'text': json.dumps(payload)}], 'isError': False}
        if fault == 'catalog-malformed':
            payload = {'endpoints': 'not-a-list'}
            return {'structuredContent': payload, 'content': [{'type': 'text', 'text': json.dumps(payload)}], 'isError': False}
        if fault == 'catalog-403':
            return {'isError': True, 'structuredContent': {'statusCode': 403, 'message': 'private detail'},
                    'content': [{'type': 'text', 'text': 'HTTP 403'}]}
        payload = {'endpoints': [{'operationId': 'createFileUpload', 'method': 'post',
                                  'path': '/api/v1/boxes/{box_id}/file-uploads', 'invocationTool': 'write_api_endpoint'}]}
        return {'structuredContent': payload, 'content': [{'type': 'text', 'text': json.dumps(payload)}], 'isError': False}
    if name == 'uploadFiles':
        (root / 'uploaded.tar').write_bytes(base64.b64decode(arguments['body_base64'], validate=True))
        return {'content': [{'type': 'text', 'text': 'HTTP 204'}], 'isError': False}
    if name == 'write_api_endpoint':
        op = arguments.get('operationId')
        op_args = arguments.get('arguments') or {}
        assert op_args.get('box_id') == 'box-1'
        if op == 'createFileUpload':
            body = op_args.get('body') or {}
            assert isinstance(body.get('path'), str) and body['path']
            assert body.get('overwrite') is True
            if fault in ('legacy-oauth', 'oauth-403'):
                return {
                    'isError': True,
                    'structuredContent': {
                        'statusCode': 403,
                        'message': 'createFileUpload needs an API key; OAuth tokens reach workload operations only',
                    },
                    'content': [{'type': 'text', 'text': 'HTTP 403'}],
                }
            if fault == '501':
                return {'isError': True, 'structuredContent': {'statusCode': 501, 'error': {'code': 'file_upload_chunks_unavailable'}},
                        'content': [{'type': 'text', 'text': 'HTTP 501'}]}
            if fault == '501-text':
                return {'isError': True, 'content': [{'type': 'text', 'text': 'HTTP 501'}]}
            if fault == '501-json-text':
                return {'isError': True, 'content': [{'type': 'text', 'text': json.dumps(
                    {'error': {'code': 'file_upload_chunks_unavailable', 'message': 'private detail'}})}]}
            if fault == '501-top-code-structured':
                payload = {'code': 'file_upload_chunks_unavailable', 'message': 'private detail'}
                return {'isError': True, 'structuredContent': payload,
                        'content': [{'type': 'text', 'text': json.dumps(payload)}]}
            if fault == '501-top-code-text':
                payload = {'code': 'file_upload_chunks_unavailable', 'message': 'private detail'}
                return {'isError': True, 'content': [{'type': 'text', 'text': json.dumps(payload)}]}
            if fault == 'unknown-op':
                return {'isError': True, 'content': [{'type': 'text', 'text': 'Unknown operationId: createFileUpload'}]}
            if fault == '403':
                return {'isError': True, 'structuredContent': {'statusCode': 403, 'message': 'private detail'},
                        'content': [{'type': 'text', 'text': 'HTTP 403'}]}
            if fault == '404':
                return {'isError': True, 'structuredContent': {'statusCode': 404, 'message': 'private detail'},
                        'content': [{'type': 'text', 'text': 'HTTP 404'}]}
            if fault == '409':
                return {'isError': True, 'structuredContent': {'statusCode': 409, 'message': 'private detail'},
                        'content': [{'type': 'text', 'text': 'HTTP 409'}]}
            if fault == '429':
                return {'isError': True, 'structuredContent': {'statusCode': 429, 'error': {'code': 'upload_capacity'}, 'message': 'private detail'},
                        'content': [{'type': 'text', 'text': 'HTTP 429'}]}
            (root / 'upload-stream.tar').write_bytes(b'')
            (root / 'upload-offset').write_text('0')
            chunk_sizes = {
                'chunk-size-256k': 256 * 1024,
                'chunk-size-2m': 2 * 1024 * 1024,
                'chunk-size-0': 0,
                'chunk-size-bool': True,
            }
            payload = {'upload_id': 'upload-1', 'upload_url': '/api/v1/boxes/box-1/file-uploads/upload-1',
                       'chunk_size_bytes': chunk_sizes.get(fault, 1048576)}
            return {'structuredContent': payload, 'content': [{'type': 'text', 'text': json.dumps(payload)}], 'isError': False}
        if op == 'appendFileUploadChunk':
            assert op_args.get('upload_id') == 'upload-1'
            current = int((root / 'upload-offset').read_text())
            assert op_args['Upload-Offset'] == current
            if current > 0:
                if fault == 'append2-501':
                    return {'isError': True, 'structuredContent': {'statusCode': 501, 'error': {'code': 'file_upload_chunks_unavailable'}},
                            'content': [{'type': 'text', 'text': 'HTTP 501'}]}
                if fault == 'append2-409':
                    return {'isError': True, 'structuredContent': {'statusCode': 409},
                            'content': [{'type': 'text', 'text': 'HTTP 409'}]}
                if fault == 'append2-500':
                    return {'isError': True, 'structuredContent': {'statusCode': 500},
                            'content': [{'type': 'text', 'text': 'HTTP 500'}]}
            chunk = base64.b64decode(op_args['body_base64'], validate=True)
            with (root / 'upload-stream.tar').open('ab') as stream:
                stream.write(chunk)
            new_offset = current + len(chunk)
            (root / 'upload-offset').write_text(str(new_offset))
            returned_offset = new_offset + 1 if fault in ('offset-mismatch', 'offset-mismatch-cancel-fail') else new_offset
            payload = {'upload_offset': returned_offset}
            if fault == 'append-text-only':
                return {'content': [{'type': 'text', 'text': json.dumps(payload)}], 'isError': False}
            return {'structuredContent': payload, 'content': [{'type': 'text', 'text': json.dumps(payload)}], 'isError': False}
        if op == 'completeFileUpload':
            assert op_args.get('upload_id') == 'upload-1'
            if fault == 'complete-fail':
                return {'isError': True, 'structuredContent': {'statusCode': 500},
                        'content': [{'type': 'text', 'text': 'HTTP 500'}]}
            if fault == 'complete-202':
                return {'content': [{'type': 'text', 'text': 'HTTP 202'}], 'isError': False}
            current = int((root / 'upload-offset').read_text())
            assert op_args['body']['total_bytes'] == current
            (root / 'uploaded.tar').write_bytes((root / 'upload-stream.tar').read_bytes())
            return {'content': [{'type': 'text', 'text': 'HTTP 204'}], 'isError': False}
        if op == 'cancelFileUpload':
            assert op_args.get('upload_id') == 'upload-1'
            if fault == 'offset-mismatch-cancel-fail':
                return {'isError': True, 'structuredContent': {'statusCode': 500},
                        'content': [{'type': 'text', 'text': 'HTTP 500'}]}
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
    elif method == 'mcpServer/tool/call':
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
        params = message['params']
        assert params['server'] == 'chosen-server'
        result = execute(params['tool'], params['arguments'])
        if fault == 'empty-ack':
            result = {}
    else:
        continue
    emit({'id': message['id'], 'result': result})
