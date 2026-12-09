#!/usr/bin/env python3
"""Move files through existing MCP tools without exposing archive base64 to the model."""
import argparse
import base64
import binascii
from contextlib import suppress
import json
import os
from pathlib import Path
import sys

from transfer_archive import Archive, DEFAULT_CHUNK_SIZE, iter_prepared_tar_chunks, prepare_tar_stream
from transfer_hosts import ChunkUploadUnavailableError, CodexHost, TransferError, tool_result


def pack_source(source):
    archive = Archive.snapshot(source).encode()
    return base64.b64encode(archive).decode('ascii')


def _parse_json_result(result, error_message):
    value = result.get('structuredContent')
    if value is None:
        content = result.get('content', [])
        if (not isinstance(content, list) or len(content) != 1 or not isinstance(content[0], dict)
                or content[0].get('type') != 'text' or not isinstance(content[0].get('text'), str)):
            raise TransferError(error_message)
        try:
            value = json.loads(content[0]['text'])
        except ValueError:
            raise TransferError(error_message) from None
    if not isinstance(value, dict):
        raise TransferError(error_message)
    return value


def _require_http_204(result, operation):
    content = result.get('content')
    # The existing server represents a successful, empty REST upload response as HTTP 204.
    if (not isinstance(content, list) or len(content) != 1 or not isinstance(content[0], dict)
            or content[0].get('type') != 'text' or content[0].get('text') != 'HTTP 204'):
        raise TransferError(f'{operation} returned no HTTP 204 acknowledgment; completion is unknown')


def _has_chunk_upload_endpoint(client):
    result = tool_result('list_api_endpoints', client.call('list_api_endpoints', {'search': 'createFileUpload'}))
    catalog = _parse_json_result(result, 'list_api_endpoints returned malformed endpoint catalog')
    endpoints = catalog.get('endpoints')
    if not isinstance(endpoints, list):
        raise TransferError('list_api_endpoints returned malformed endpoint catalog')
    return any(isinstance(entry, dict) and entry.get('operationId') == 'createFileUpload' for entry in endpoints)


def _write_api(client, operation_id, arguments):
    return tool_result(
        'write_api_endpoint',
        client.call('write_api_endpoint', {'operationId': operation_id, 'arguments': arguments}),
    )


def _upload_legacy(client, box, source, destination):
    result = tool_result('uploadFiles', client.call('uploadFiles', {'box_id': box, 'path': destination,
                                                                    'body_base64': pack_source(source)}))
    _require_http_204(result, 'uploadFiles')
    return {'operation': 'upload', 'status': 'completed', 'box_id': box, 'destination': destination}


def upload(client, box, source, destination):
    plan = prepare_tar_stream(source)
    if not _has_chunk_upload_endpoint(client):
        return _upload_legacy(client, box, source, destination)
    try:
        session_result = _write_api(
            client,
            'createFileUpload',
            {'box_id': box, 'body': {'path': destination, 'overwrite': True}},
        )
    except ChunkUploadUnavailableError:
        return _upload_legacy(client, box, source, destination)

    session = _parse_json_result(session_result, 'createFileUpload returned malformed session metadata')
    upload_id = session.get('upload_id')
    if not isinstance(upload_id, str) or not upload_id:
        raise TransferError('createFileUpload returned an invalid upload_id')

    completing = False
    try:
        raw_chunk_size = session.get('chunk_size_bytes')
        if raw_chunk_size is None:
            chunk_size = DEFAULT_CHUNK_SIZE
        elif not isinstance(raw_chunk_size, int) or isinstance(raw_chunk_size, bool) or raw_chunk_size <= 0:
            raise TransferError('createFileUpload returned an invalid chunk_size_bytes')
        else:
            chunk_size = min(raw_chunk_size, DEFAULT_CHUNK_SIZE)

        offset = 0
        for chunk in iter_prepared_tar_chunks(plan, chunk_size):
            append_result = _write_api(
                client,
                'appendFileUploadChunk',
                {
                    'box_id': box,
                    'upload_id': upload_id,
                    'Upload-Offset': offset,
                    'body_base64': base64.b64encode(chunk).decode('ascii'),
                },
            )
            ack = _parse_json_result(append_result, 'appendFileUploadChunk returned malformed offset acknowledgment')
            next_offset = ack.get('upload_offset')
            expected_offset = offset + len(chunk)
            if not isinstance(next_offset, int) or isinstance(next_offset, bool) or next_offset != expected_offset:
                raise TransferError('appendFileUploadChunk returned an unexpected upload_offset; upload aborted')
            offset = expected_offset

        completing = True
        complete_result = _write_api(
            client,
            'completeFileUpload',
            {
                'box_id': box,
                'upload_id': upload_id,
                'body': {'total_bytes': offset},
            },
        )
        _require_http_204(complete_result, 'completeFileUpload')
        return {'operation': 'upload', 'status': 'completed', 'box_id': box, 'destination': destination}
    except BaseException:
        if not completing:
            with suppress(Exception):
                _write_api(client, 'cancelFileUpload', {'box_id': box, 'upload_id': upload_id})
        raise


def download(client, box, source, destination):
    if os.path.lexists(destination):
        raise TransferError('Choose a new local download directory; the destination already exists')
    result = client.call('downloadFiles', {'box_id': box, 'path': source})
    value = _parse_json_result(result, 'MCP download did not return its archive object')
    if not isinstance(value.get('base64'), str):
        raise TransferError('MCP download is missing archive bytes')
    save_archive(value['base64'], destination)
    return {'operation': 'download', 'status': 'completed', 'box_id': box,
            'destination': str(Path(destination).absolute())}


def save_archive(encoded, destination):
    try:
        raw = base64.b64decode(encoded, validate=True)
    except (binascii.Error, ValueError):
        raise TransferError('MCP download returned invalid base64') from None
    Archive.decode(raw).save(destination)


def absolute_path(value):
    if not value.startswith('/'):
        raise argparse.ArgumentTypeError('expected an absolute path')
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--host', choices=('codex',), required=True)
    parser.add_argument('--server', required=True, help='Existing selected host MCP connection name')
    parser.add_argument('operation', choices=('upload', 'download'))
    parser.add_argument('--box', required=True)
    parser.add_argument('--source', required=True, type=absolute_path)
    parser.add_argument('--destination', required=True, type=absolute_path)
    args = parser.parse_args()
    try:
        with CodexHost(args.server) as client:
            operation = upload if args.operation == 'upload' else download
            result = operation(client, args.box, args.source, args.destination)
        print(json.dumps(result, separators=(',', ':')))
        return 0
    except Exception as error:
        # Raw transport exceptions and tool results can contain credentials or archive data.
        detail = str(error) if isinstance(error, (TransferError, ValueError)) else type(error).__name__
        print('BoxLite file transfer failed: ' + detail + '. No automatic retry.', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
