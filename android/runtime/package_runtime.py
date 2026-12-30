"""Build APK input files from the verified archives downloaded by prepare.sh."""

import hashlib
import importlib.util
import io
from importlib._bootstrap_external import _code_to_hash_pyc
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import sys
import zipfile

ABIS = {'armeabi-v7a': 'ARM', 'arm64-v8a': 'AArch64'}
LIB = 'usr/lib/'
STDLIB = LIB + 'python3.12/'
PLATFORM_LIBS = {'libc.so', 'libm.so', 'libdl.so', 'liblog.so', 'libandroid.so'}
SAFE_NAME = re.compile(r'[A-Za-z0-9_.+-]+')


def bytecode(output, name, source):
    code = compile(source, f'lineup-runtime/{name}', 'exec', dont_inherit=True, optimize=0)
    output.writestr(zipfile.ZipInfo(name + 'c'), _code_to_hash_pyc(code, importlib.util.source_hash(source), checked=False))


def bundle_extractor(work, assets):
    with zipfile.ZipFile(work / 'yt-dlp') as source, zipfile.ZipFile(assets / 'extractor.zip', 'w') as bundle:
        names = source.namelist()
        for required in ('yt_dlp/__init__.py', 'yt_dlp_ejs/yt/solver/core.min.js', 'yt_dlp_ejs/yt/solver/lib.min.js'):
            if required not in names:
                raise ValueError(f'Signed yt-dlp archive lacks {required}')
        bytecode(bundle, '__main__.py', Path(__file__).with_name('worker.py').read_bytes())
        for name in sorted(names):
            if name.endswith('/') or not name.startswith(('yt_dlp/', 'yt_dlp_ejs/')):
                continue
            data = source.read(name)
            if name.endswith('.py'):
                bytecode(bundle, name, data)
            else:
                bundle.writestr(zipfile.ZipInfo(name), data)


def bundle_stdlib(source, assets, index):
    with zipfile.ZipFile(assets / 'stdlib.zip', 'w') as bundle:
        for path in sorted(index):
            bytecode(bundle, path.removeprefix(STDLIB), source.read(path))
    # Respect OpenSSL's default configuration and trust store with no dependencies on device paths.
    for path in ('cert.pem', 'openssl.cnf'):
        (assets / path).write_bytes(source.read(f'usr/etc/tls/{path}'))


def stdlib_index(source):
    return {entry.filename: entry.CRC for entry in source.infolist()
            if entry.filename.startswith(STDLIB) and entry.filename.endswith('.py')
            and not entry.filename.startswith((STDLIB + 'site-packages/', STDLIB + 'test/', STDLIB + 'idlelib/'))
            and entry.filename != STDLIB + '_sysconfigdata__linux_.py'}


def native_runtime(aar, source, abi, dest):
    dest.mkdir(parents=True)
    readelf = os.environ.get('READELF', 'readelf')
    links = {}
    deps = set()

    def emit(target, data):
        if not SAFE_NAME.fullmatch(target):
            raise ValueError(f'Invalid native filename: {target}')
        path = dest / target
        path.write_bytes(data)
        details = subprocess.check_output([readelf, '-hWld', path], text=True)
        machine = re.search(r'^\s*Machine:\s+(\S+)', details, re.M)
        if not machine or machine[1] != ABIS[abi]:
            raise ValueError(f'Wrong architecture for {target} ({abi})')
        page_size = 16384 if abi == 'arm64-v8a' else 4096
        for row in details.splitlines():
            fields = row.split()
            if fields and fields[0] == 'LOAD':
                if int(fields[-1], 16) < page_size or (int(fields[1], 16) - int(fields[2], 16)) % page_size:
                    raise ValueError(f'{target} ({abi}) lacks page alignment for {page_size}-byte pages')
        deps.update(re.findall(r'\(NEEDED\).*?\[([^]]+)\]', details))

    emit('liblr_python.so', aar.read(f'jni/{abi}/libpython.so'))
    emit('liblr_qjs.so', aar.read(f'jni/{abi}/libqjs.so'))
    for entry in sorted(source.namelist()):
        filename = entry.removeprefix(STDLIB + 'lib-dynload/')
        if filename == entry or not filename.endswith('.so'):
            continue
        # Terminal, device, database and test extensions are not used by the metadata worker.
        if filename.startswith(('_test', '_xx', 'xx', '_ctypes_test.', '_curses', '_dbm.', '_gdbm.',
                                '_sqlite3.', '_crypt.', 'audioop.', 'ossaudiodev.', 'readline.')):
            continue
        target = f'liblr_ext_{filename}'
        emit(target, source.read(entry))
        links[f'dynload/{filename}'] = target

    done = set(PLATFORM_LIBS)
    while missing := sorted(deps - done):
        for name in missing:
            if not SAFE_NAME.fullmatch(name):
                raise ValueError(f'Invalid dependency name: {name}')
            path = PurePosixPath(LIB, name)
            # ZIP records Termux's SONAME aliases as Unix symlinks. Resolve them at build time.
            seen = set()
            while stat.S_ISLNK(source.getinfo(str(path)).external_attr >> 16):
                if path in seen:
                    raise ValueError(f'Cyclic library alias: {path}')
                seen.add(path)
                next_name = source.read(str(path)).decode()
                if not SAFE_NAME.fullmatch(next_name):
                    raise ValueError(f'Invalid library alias: {next_name}')
                path = PurePosixPath(LIB, next_name)
            target = f'liblr_dep_{path.name.removesuffix(".so")}.so'
            if not (dest / target).exists():
                emit(target, source.read(str(path)))
            links[f'needed/{name}'] = target
            done.add(name)
    return links


def main(work, out, abis):
    if not abis or len(abis) != len(set(abis)) or any(abi not in ABIS for abi in abis):
        raise ValueError('LINEUP_RUNTIME_ABIS must list one or both of armeabi-v7a and arm64-v8a')
    stage = work / 'stage'
    assets = stage / 'assets' / 'resolver'
    assets.mkdir(parents=True)
    bundle_extractor(work, assets)
    expected = None
    with zipfile.ZipFile(work / 'python.aar') as aar:
        for abi in abis:
            with zipfile.ZipFile(io.BytesIO(aar.read(f'jni/{abi}/libpython.zip.so'))) as source:
                common = stdlib_index(source), source.getinfo('usr/etc/tls/cert.pem').CRC, source.getinfo('usr/etc/tls/openssl.cnf').CRC
                links = native_runtime(aar, source, abi, stage / 'lib' / abi)
                if expected is None:
                    expected = common, links
                    bundle_stdlib(source, assets, common[0])
                elif expected != (common, links):
                    raise ValueError(f'Python native filenames or shared Python resources differ for {abi}')
    (assets / 'native-links.txt').write_text(''.join(f'{alias} {target}\n' for alias, target in sorted(links.items())), encoding='ascii')
    notices = assets / 'notices'
    shutil.copytree(work / 'notices', notices)
    (notices / 'origins.txt').write_text(
        'yt-dlp 2026.12.12: https://github.com/yt-dlp/yt-dlp/tree/2026.12.12\n'
        'yt-dlp-ejs 0.9.0: https://github.com/yt-dlp/ejs/tree/0.9.0\n'
        'Android binaries, build instructions and Termux dependency provenance:\n'
        'https://github.com/yausername/youtubedl-android/tree/0.18.1\n'
        'https://github.com/termux/termux-packages\n'
        'CPython 3.12.11: https://github.com/python/cpython/tree/v3.12.11\n'
        'QuickJS 2025-04-26: https://bellard.org/quickjs/quickjs-2025-04-26.tar.xz\n', encoding='ascii')
    version = hashlib.sha256()
    for path in sorted(assets.iterdir()):
        if path.is_file():
            version.update(path.name.encode('ascii') + b'\0')
            with path.open('rb') as data:
                version.update(hashlib.file_digest(data, 'sha256').digest())
    (assets / 'version').write_text(version.hexdigest() + '\n', encoding='ascii')

    assets_out = out / 'assets' / 'resolver'
    if assets_out.exists():
        shutil.rmtree(assets_out)
    shutil.copytree(assets, assets_out, copy_function=shutil.copyfile)
    for abi in ABIS:
        abi_out = out / 'lib' / abi
        for old in abi_out.glob('liblr_*.so'):
            old.unlink()
        if abi in abis:
            abi_out.mkdir(parents=True, exist_ok=True)
            for path in sorted((stage / 'lib' / abi).iterdir()):
                shutil.copyfile(path, abi_out / path.name)


if __name__ == '__main__':
    main(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3].split())
