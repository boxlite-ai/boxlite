"""Archive I/O for an authorized Claude transfer. File bytes use standard streams."""
import base64
import json
import os
from pathlib import Path
import re
import sys

from transfer import TransferError, pack_source, save_archive
from transfer_archive import iter_tar_chunks, prepare_tar_stream


def saved_archive(receipt):
    # A server can imitate a persistence notice. Select its file from the host-reported session.
    transcript = Path(receipt['transcriptPath'])
    directory = transcript.with_suffix('') / 'tool-results'
    path = Path(receipt['path'])
    if (not transcript.is_absolute() or transcript.suffix != '.jsonl' or '..' in transcript.parts
            or not path.is_absolute() or '..' in path.parts):
        raise TransferError('Invalid saved download result')
    server = re.sub(r'[^A-Za-z0-9_-]', '_', receipt['connection'])
    name_pattern = re.compile(r'mcp-' + re.escape(server) + r'-downloadFiles-(\d+)-[a-z0-9]+\.txt')
    candidate = None
    for entry in directory.glob('*.txt'):
        match = name_pattern.fullmatch(entry.name)
        if match and receipt['started'] <= int(match[1]) <= receipt['finished']:
            if candidate is not None:
                raise TransferError('Saved result cannot be identified for this download')
            candidate = entry
    if candidate is None or candidate.resolve() != path.resolve():
        raise TransferError('Saved result cannot be identified for this download')
    value = json.loads(candidate.read_bytes())
    if not isinstance(value, dict) or not isinstance(value.get('base64'), str):
        raise TransferError('Saved result is missing archive bytes')
    return value['base64']


def _parse_chunk_size(raw):
    if isinstance(raw, bool):
        raise ValueError('chunk_size must be a positive integer')
    if isinstance(raw, int):
        if raw <= 0:
            raise ValueError('chunk_size must be a positive integer')
        return raw
    if not isinstance(raw, str) or not re.fullmatch(r'[1-9][0-9]*', raw):
        raise ValueError('chunk_size must be a positive integer')
    return int(raw)


def main(operation, path, *extra):
    if not Path(path).is_absolute():
        raise TransferError('Use an absolute local path')
    if operation == 'pack-chunks':
        if len(extra) != 1:
            raise TransferError('pack-chunks requires chunk_size')
        chunk_size = _parse_chunk_size(extra[0])
        for chunk in iter_tar_chunks(path, chunk_size):
            sys.stdout.write(f'{len(chunk)} {base64.b64encode(chunk).decode("ascii")}\n')
            sys.stdout.flush()
        return
    if extra:
        raise TransferError('Unexpected archive arguments')
    if operation == 'pack':
        sys.stdout.write(pack_source(path))
    elif operation == 'check-source':
        prepare_tar_stream(path)
    elif operation == 'check':
        if os.path.lexists(path):
            raise TransferError('Choose a new local download directory; the destination already exists')
    elif operation == 'save':
        save_archive(sys.stdin.buffer.read(), path)
    elif operation == 'save-result':
        receipt = json.loads(sys.stdin.buffer.read(32768))
        save_archive(saved_archive(receipt), path)
    else:
        raise TransferError('Unknown archive operation')


if __name__ == '__main__':
    try:
        main(*sys.argv[1:])
    except (ValueError, TransferError) as error:
        print(str(error), file=sys.stderr)
        sys.exit(2)
    except OSError as error:
        print(error.strerror or 'Archive I/O failed', file=sys.stderr)
        sys.exit(2)
