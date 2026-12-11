"""Snapshot file trees and publish validated tar contents into a new directory."""
from __future__ import annotations

from collections.abc import Iterator
from contextlib import suppress
from dataclasses import dataclass
import ctypes
import errno
import io
import os
from pathlib import Path, PurePosixPath
import secrets
import stat
import sys
import tarfile


MAX_UPLOAD_BYTES = 8 * 1024 * 1024
DEFAULT_CHUNK_SIZE = 1024 * 1024
STREAM_READ_SIZE = 64 * 1024


def _padded(size, alignment):
    return size + (-size % alignment)


def _tar_member(name, kind, size=0, linkname='', mode=0o600):
    member = tarfile.TarInfo(name)
    member.type = kind
    member.size = size
    member.linkname = linkname
    member.mode = mode
    return member


def safe_name(name):
    if not isinstance(name, str) or not name or '\\' in name or any(ord(c) < 32 for c in name):
        raise ValueError('Invalid archive path')
    parts = name.split('/')
    if name.startswith('/') or '..' in parts:
        raise ValueError('Unsafe archive path')
    return str(PurePosixPath(name))


def open_node(name, parent=None, directory=False):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    if directory:
        flags |= os.O_DIRECTORY
    return os.open(name, flags, dir_fd=parent)


def _file_stat_key(st):
    return (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns)


@dataclass(frozen=True)
class _StreamEntry:
    name: str
    kind: bytes
    mode: int
    size: int = 0
    linkname: str = ''
    stat_key: tuple[int, int, int, int, int] | None = None


class _StreamSink:
    """Bounded-buffer binary sink for streaming tarfile output in fixed chunks."""
    def __init__(self, max_bytes=None):
        self.buf = bytearray()
        self.total_written = 0
        self.max_bytes = max_bytes

    def write(self, data):
        size = len(data)
        self.total_written += size
        if self.max_bytes is not None and self.total_written > self.max_bytes:
            raise ValueError(f'Tar archive exceeds {self.max_bytes} bytes')
        self.buf.extend(data)
        return size

    def take(self, size):
        chunk = bytes(memoryview(self.buf)[:size])
        del self.buf[:size]
        return chunk

    def drain(self, chunk_size):
        while len(self.buf) >= chunk_size:
            yield self.take(chunk_size)


def _collect_stream_entries(source_path, max_bytes=None):
    directories = {}
    files = {}
    archive_size = 2 * tarfile.BLOCKSIZE

    def reserve(member):
        nonlocal archive_size
        archive_size += len(member.tobuf(tarfile.PAX_FORMAT))
        archive_size += _padded(member.size, tarfile.BLOCKSIZE)
        if max_bytes is not None and _padded(archive_size, tarfile.RECORDSIZE) > max_bytes:
            raise ValueError(f'Tar archive exceeds {max_bytes} bytes')

    def visit_entry(parent, entry_name, name):
        if stat.S_ISLNK(os.stat(entry_name, dir_fd=parent, follow_symlinks=False).st_mode):
            safe = safe_name(name)
            target = os.readlink(entry_name, dir_fd=parent)
            reserve(_tar_member(safe, tarfile.SYMTYPE, linkname=target))
            files[safe] = _StreamEntry(safe, tarfile.SYMTYPE, 0o600, linkname=target)
            return
        fd = open_node(entry_name, parent)
        try:
            visit(fd, name)
        finally:
            os.close(fd)

    def visit(fd, name):
        before = os.fstat(fd)
        if stat.S_ISDIR(before.st_mode):
            safe = safe_name(name or '.')
            mode = before.st_mode & 0o700
            reserve(_tar_member(safe, tarfile.DIRTYPE, mode=mode))
            directories[safe] = mode
            with os.scandir(fd) as children:
                for child in children:
                    relative = f'{name}/{child.name}' if name else child.name
                    visit_entry(fd, child.name, relative)
        elif stat.S_ISREG(before.st_mode):
            safe = safe_name(name)
            mode = before.st_mode & 0o700
            stat_key = _file_stat_key(before)
            reserve(_tar_member(safe, tarfile.REGTYPE, before.st_size, mode=mode))
            files[safe] = _StreamEntry(safe, tarfile.REGTYPE, mode, size=before.st_size, stat_key=stat_key)
        else:
            raise ValueError('Only regular files, directories and symbolic links are supported')

    parent = os.open(source_path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        entry = source_path.name or '.'
        mode = os.stat(entry, dir_fd=parent, follow_symlinks=False).st_mode
        single_file = not stat.S_ISDIR(mode)
        visit_entry(parent, entry, entry if single_file else '')
    finally:
        os.close(parent)

    if (not single_file and '.' not in directories) or (single_file and directories):
        raise ValueError('Source changed while being read')
    ordered = []
    if not single_file:
        ordered.append(_StreamEntry('.', tarfile.DIRTYPE, directories['.']))
    for dir_name in sorted(d for d in directories if d != '.'):
        ordered.append(_StreamEntry(dir_name, tarfile.DIRTYPE, directories[dir_name]))
    for file_name in sorted(files):
        ordered.append(files[file_name])
    return single_file, ordered


def _open_relative_file(source_path, single_file, rel_name):
    parent = os.open(source_path.parent, os.O_RDONLY | os.O_DIRECTORY)
    cur = None
    try:
        if single_file:
            return open_node(source_path.name, parent)
        cur = open_node(source_path.name or '.', parent, directory=True)
        parts = PurePosixPath(rel_name).parts
        for part in parts[:-1]:
            next_fd = open_node(part, cur, directory=True)
            os.close(cur)
            cur = next_fd
        fd = open_node(parts[-1], cur)
        return fd
    except OSError as error:
        if error.errno in (errno.ENOENT, errno.ENOTDIR, errno.ELOOP):
            raise ValueError('Source changed while being read') from None
        raise
    finally:
        if cur is not None:
            os.close(cur)
        os.close(parent)


def _validate_positive_int(value, name):
    if not isinstance(value, int) or isinstance(value, bool) or value <= 0:
        raise ValueError(f'{name} must be a positive integer')


def prepare_tar_stream(source, *, max_bytes=None):
    """Collect and validate source entries for pass-2 tar streaming."""
    if max_bytes is not None:
        _validate_positive_int(max_bytes, 'max_bytes')
    source_path = Path(source).absolute()
    single_file, entries = _collect_stream_entries(source_path, max_bytes=max_bytes)
    return source_path, single_file, entries


def iter_prepared_tar_chunks(plan, chunk_size=DEFAULT_CHUNK_SIZE, *, max_bytes=None) -> Iterator[bytes]:
    """Stream a prepared PAX tar plan in fixed-size chunks."""
    _validate_positive_int(chunk_size, 'chunk_size')
    if max_bytes is not None:
        _validate_positive_int(max_bytes, 'max_bytes')
    source_path, single_file, entries = plan
    sink = _StreamSink(max_bytes=max_bytes)
    with tarfile.open(fileobj=sink, mode='w|', format=tarfile.PAX_FORMAT) as archive:
        for entry in entries:
            if entry.kind != tarfile.REGTYPE:
                member = _tar_member(entry.name, entry.kind, linkname=entry.linkname, mode=entry.mode)
                archive.addfile(member)
                yield from sink.drain(chunk_size)
                continue

            member = _tar_member(entry.name, tarfile.REGTYPE, size=entry.size, mode=entry.mode)
            fd = _open_relative_file(source_path, single_file, entry.name)
            try:
                before = os.fstat(fd)
                if not stat.S_ISREG(before.st_mode) or _file_stat_key(before) != entry.stat_key:
                    raise ValueError('Source changed while being read')
                header = member.tobuf(tarfile.PAX_FORMAT)
                archive.fileobj.write(header)
                archive.offset += len(header)
                yield from sink.drain(chunk_size)
                bytes_read = 0
                while bytes_read < entry.size:
                    data = os.read(fd, min(STREAM_READ_SIZE, entry.size - bytes_read))
                    if not data:
                        break
                    archive.fileobj.write(data)
                    bytes_read += len(data)
                    yield from sink.drain(chunk_size)
                after = os.fstat(fd)
                if _file_stat_key(after) != entry.stat_key or bytes_read != entry.size:
                    raise ValueError('Source changed while being read')
                blocks, remainder = divmod(entry.size, tarfile.BLOCKSIZE)
                if remainder > 0:
                    archive.fileobj.write(tarfile.NUL * (tarfile.BLOCKSIZE - remainder))
                    blocks += 1
                archive.offset += blocks * tarfile.BLOCKSIZE
            finally:
                os.close(fd)
            yield from sink.drain(chunk_size)

    yield from sink.drain(chunk_size)
    if sink.buf:
        yield bytes(sink.buf)


def iter_tar_chunks(source, chunk_size=DEFAULT_CHUNK_SIZE, *, max_bytes=None) -> Iterator[bytes]:
    """Stream a deterministic PAX tar archive of source in fixed-size chunks."""
    _validate_positive_int(chunk_size, 'chunk_size')
    plan = prepare_tar_stream(source, max_bytes=max_bytes)
    yield from iter_prepared_tar_chunks(plan, chunk_size, max_bytes=max_bytes)


@dataclass(frozen=True)
class SymbolicLink:
    target: str


class _DownloadTarInfo(tarfile.TarInfo):
    def _proc_member(self, archive):
        # Keep the on-wire end before tarfile substitutes a sparse logical size
        # or advances offset_data past an in-band GNU sparse map.
        stored_size = self.size
        member = super()._proc_member(archive)
        if member is self:
            self.stored_end = self.offset_data + stored_size
        return member


@dataclass
class _SparseFile:
    size: int
    extents: list[tuple[int, memoryview]]

    @classmethod
    def decode(cls, member, raw, next_header):
        pos = member.offset_data
        end = member.stored_end
        if not pos <= end <= len(raw) or _padded(end, tarfile.BLOCKSIZE) != next_header:
            raise ValueError('Truncated sparse archive member')
        extents = []
        previous_end = 0
        for offset, length in member.sparse:
            if offset < 0 or length < 0 or offset + length > member.size:
                raise ValueError('Invalid sparse extent')
            if not length:  # GNU headers may have unused (0, 0) slots.
                continue
            if offset < previous_end or pos + length > end:
                raise ValueError('Invalid sparse extent')
            extents.append((offset, raw[pos:pos + length]))
            previous_end = offset + length
            pos += length
        if pos != end:
            raise ValueError('Sparse extents do not match stored size')
        return cls(member.size, extents)

    def write(self, stream):
        for offset, chunk in self.extents:
            stream.seek(offset)
            stream.write(chunk)
        stream.truncate(self.size)


def _publish_directory(source_parent, source, target_parent, target):
    libc = ctypes.CDLL(None, use_errno=True)
    if sys.platform == 'darwin':
        rename = getattr(libc, 'renameatx_np', None)
        flag = 0x4  # RENAME_EXCL
    else:
        rename = getattr(libc, 'renameat2', None)
        flag = 1  # RENAME_NOREPLACE
    if rename is None:
        raise ValueError('Atomic download placement is unavailable on this host')
    rename.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint)
    rename.restype = ctypes.c_int
    if rename(source_parent, os.fsencode(source), target_parent, os.fsencode(target), flag):
        error = ctypes.get_errno()
        if error in (errno.ENOSYS, errno.ENOTSUP, errno.EINVAL):
            raise ValueError('Destination filesystem does not support atomic download placement')
        raise OSError(error, os.strerror(error), target)


def _clear_staging_directory(directory):
    for name in os.listdir(directory):
        mode = os.stat(name, dir_fd=directory, follow_symlinks=False).st_mode
        if not stat.S_ISDIR(mode):
            os.unlink(name, dir_fd=directory)
            continue
        # Publication can fail after restrictive directory modes have been restored.
        if mode & 0o700 != 0o700:
            os.chmod(name, 0o700, dir_fd=directory, follow_symlinks=False)
        child = open_node(name, directory, directory=True)
        try:
            _clear_staging_directory(child)
        finally:
            os.close(child)
        os.rmdir(name, dir_fd=directory)


class Archive:
    """Own a validated in-memory tree and expose snapshot, encode and save operations."""
    def __init__(self):
        self.parents = set()
        self.files = {}
        self.directory_modes = {}
        self.single_file = False
        self.file_modes = {}

    def add(self, name, data=None, *, mode=None):
        name = safe_name(name)
        if name == '.' and data is not None:
            raise ValueError('Archive root must be a directory')
        if name in self.files or (name != '.' and name in self.directory_modes):
            raise ValueError('Duplicate archive path')
        parents = {str(parent) for parent in PurePosixPath(name).parents if str(parent) != '.'}
        if any(parent in self.files for parent in parents) or (data is not None and name in self.parents):
            raise ValueError('Archive file/directory conflict')
        self.parents.update(parents)
        if data is not None:
            self.files[name] = data
            if not isinstance(data, SymbolicLink):
                self.file_modes[name] = 0o600 if mode is None else mode & 0o700
        else:
            self.directory_modes[name] = 0o700 if mode is None else mode & 0o700

    def tree(self):
        return (self.directory_modes.keys() | self.parents) - {'.'}, self.files

    @classmethod
    def snapshot(cls, source):
        source = Path(source).absolute()
        result = cls()
        archive_size = 2 * tarfile.BLOCKSIZE  # End-of-archive marker.

        def reserve(member):
            nonlocal archive_size
            archive_size += len(member.tobuf(tarfile.PAX_FORMAT))
            archive_size += _padded(member.size, tarfile.BLOCKSIZE)
            if _padded(archive_size, tarfile.RECORDSIZE) > MAX_UPLOAD_BYTES:
                raise ValueError('Upload tar archive exceeds the 8 MiB limit')

        def visit_entry(parent, entry, name):
            if stat.S_ISLNK(os.stat(entry, dir_fd=parent, follow_symlinks=False).st_mode):
                target = os.readlink(entry, dir_fd=parent)
                reserve(_tar_member(name, tarfile.SYMTYPE, linkname=target))
                result.add(name, SymbolicLink(target))
                return
            fd = open_node(entry, parent)
            try:
                visit(fd, name)
            finally:
                os.close(fd)

        def visit(fd, name):
            before = os.fstat(fd)
            if stat.S_ISDIR(before.st_mode):
                reserve(_tar_member(name or '.', tarfile.DIRTYPE, mode=before.st_mode & 0o700))
                result.add(name or '.', mode=before.st_mode)
                with os.scandir(fd) as children:
                    for child in children:
                        relative = f'{name}/{child.name}' if name else child.name
                        visit_entry(fd, child.name, relative)
            elif stat.S_ISREG(before.st_mode):
                reserve(_tar_member(name, tarfile.REGTYPE, before.st_size))
                with os.fdopen(os.dup(fd), 'rb') as stream:
                    data = stream.read(before.st_size + 1)
                after = os.fstat(fd)
                if (before.st_size, before.st_mtime_ns, before.st_ctime_ns) != (
                        after.st_size, after.st_mtime_ns, after.st_ctime_ns) or len(data) != before.st_size:
                    raise ValueError('Source changed while being read')
                result.add(name, data, mode=before.st_mode)
            else:
                raise ValueError('Only regular files, directories and symbolic links are supported')

        parent = os.open(source.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            entry = source.name or '.'
            mode = os.stat(entry, dir_fd=parent, follow_symlinks=False).st_mode
            result.single_file = not stat.S_ISDIR(mode)
            visit_entry(parent, entry, entry if result.single_file else '')
        finally:
            os.close(parent)
        return result

    def encode(self):
        output = io.BytesIO()
        directories, files = self.tree()
        entries = [(d, None) for d in sorted(directories)] + sorted(files.items())
        if not self.single_file:
            entries.insert(0, ('.', None))
        with tarfile.open(fileobj=output, mode='w', format=tarfile.PAX_FORMAT) as archive:
            for name, data in entries:
                if data is None:
                    member = _tar_member(name, tarfile.DIRTYPE, mode=self.directory_modes.get(name, 0o700))
                elif isinstance(data, SymbolicLink):
                    member = _tar_member(name, tarfile.SYMTYPE, linkname=data.target)
                else:
                    member = _tar_member(name, tarfile.REGTYPE, len(data), mode=self.file_modes[name])
                archive.addfile(member, io.BytesIO(data) if isinstance(data, bytes) else None)
        return output.getvalue()

    @classmethod
    def decode(cls, raw):
        if len(raw) % 512:
            raise ValueError('Truncated archive')
        result = cls()
        with tarfile.open(fileobj=io.BytesIO(raw), mode='r:', tarinfo=_DownloadTarInfo) as archive:
            for member in archive:
                if member.size < 0:
                    raise ValueError('Negative archive member size')
                name = member.name
                if member.sparse is not None:
                    if not member.isfile():
                        raise ValueError('Invalid sparse archive member')
                    result.add(name, _SparseFile.decode(member, memoryview(raw), archive.offset), mode=member.mode)
                elif member.isfile():
                    if member.offset_data + member.size > len(raw):
                        raise ValueError('Truncated archive member')
                    data = archive.extractfile(member).read()
                    if len(data) != member.size:
                        raise ValueError('Truncated archive member')
                    result.add(name, data, mode=member.mode)
                elif member.isdir():
                    result.add(name, mode=member.mode)
                elif member.issym() and member.linkname:
                    result.add(name, SymbolicLink(member.linkname))
                else:
                    raise ValueError('Unsupported archive member')
            # tarfile can stop iteration without raising after a malformed member header.
            tail_size = len(raw) - archive.offset
            if tail_size < 1024 or raw.count(b'\0', archive.offset) != tail_size:
                raise ValueError('Missing or invalid tar end marker')
        return result

    def save(self, destination):
        directories, files = self.tree()
        destination = Path(destination).absolute()
        parent = os.open(destination.parent, os.O_RDONLY | os.O_DIRECTORY)
        stage_name = None
        root = None
        try:
            candidate = '.boxlite-download-' + secrets.token_hex(16)
            os.mkdir(candidate, 0o700, dir_fd=parent)
            stage_name = candidate
            root = open_node(stage_name, parent, directory=True)
            for name in sorted(directories, key=lambda p: (p.count('/'), p)):
                fd = self._open_directory(root, PurePosixPath(name).parent)
                try:
                    os.mkdir(PurePosixPath(name).name, 0o700, dir_fd=fd)
                finally:
                    os.close(fd)
            for name, data in files.items():
                fd = self._open_directory(root, PurePosixPath(name).parent)
                try:
                    if isinstance(data, SymbolicLink):
                        os.symlink(data.target, PurePosixPath(name).name, dir_fd=fd)
                        continue
                    file_fd = os.open(PurePosixPath(name).name,
                                      os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=fd)
                    with os.fdopen(file_fd, 'w+b') as stream:
                        if isinstance(data, _SparseFile):
                            data.write(stream)
                        else:
                            stream.write(data)
                        stream.flush()
                        os.fchmod(stream.fileno(), self.file_modes[name])
                finally:
                    os.close(fd)
            # Children need traversable parents until their final modes are set.
            for name in sorted(self.directory_modes, key=lambda p: len(PurePosixPath(p).parts), reverse=True):
                fd = self._open_directory(root, PurePosixPath(name))
                try:
                    os.fchmod(fd, self.directory_modes[name])
                finally:
                    os.close(fd)
            # Rename within the same parent even when the root is now read-only.
            _publish_directory(parent, stage_name, parent, destination.name)
            stage_name = None
            try:
                reported = os.stat(destination, follow_symlinks=False)
            except OSError:
                raise ValueError('Download was written but the requested path no longer identifies it') from None
            if not os.path.samestat(os.fstat(root), reported):
                raise ValueError('Download was written but the requested path no longer identifies it')
        finally:
            if root is not None:
                if stage_name is not None:
                    with suppress(OSError):
                        os.fchmod(root, 0o700)
                        _clear_staging_directory(root)
                os.close(root)
            if stage_name is not None:
                with suppress(OSError):
                    os.rmdir(stage_name, dir_fd=parent)
            os.close(parent)

    @staticmethod
    def _open_directory(root, path):
        fd = os.dup(root)
        try:
            for component in path.parts:
                next_fd = open_node(component, fd, directory=True)
                os.close(fd)
                fd = next_fd
            return fd
        except BaseException:
            os.close(fd)
            raise
