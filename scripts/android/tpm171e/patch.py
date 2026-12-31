#!/usr/bin/env python3
"""Build a separate experimental VP9 HDR driver for the Philips 65OLED873 OC/4718.

Usage: uv run --with pyelftools --with ziglang==0.14.1 patch.py stock.ko hdr.ko
Keep the original. This does not install a module or modify a firmware image.
"""

import argparse
import hashlib
import io
from pathlib import Path
import struct
import subprocess
import sys
import tempfile

from elftools.elf.elffile import ELFFile


STOCK_SHA256 = '7c9beee7c57ce276357eb4ee8a031ea3c8e5eebd42230df5b073ae557633bea9'
SOURCE = Path(__file__).resolve().parent
# Original symbol, byte offset, original A32 instruction, adapter entry.
SITES = (
    ('VDEC_GetHdrMetaData', 0x44, 0xea00000b, 'query_vp9'),
    ('iVP9UpdateSeqHeader', 0x3c0, 0xe1a00007, 'publish_gamut'),
    ('vVP9ShowFrameBuffers', 0xac, 0x0a00005d, 'check_sequence'),
)


def symbol(elf, name):
    entry, = elf.get_section_by_name('.symtab').get_symbol_by_name(name)
    if entry['st_shndx'] != elf.get_section_index('.text'):
        raise ValueError(f'{name} is not in .text')
    return entry['st_value']


def build(elf, start, directory):
    # Resolve branches entirely within .text. Loading the module at a different
    # base must not require absolute addresses or new runtime imports.
    query = symbol(elf, 'VDEC_GetHdrMetaData')
    show = symbol(elf, 'vVP9ShowFrameBuffers')
    targets = {
        '_VDEC_GetEsInfo': symbol(elf, '_VDEC_GetEsInfo'),
        '_VDEC_Es2Vdp': symbol(elf, '_VDEC_Es2Vdp'),
        '_VDEC_GetEsInfoKeep': symbol(elf, '_VDEC_GetEsInfoKeep'),
        'query_empty': query + 0x78,
        'query_done': query + 0xa8,
        'publish_done': symbol(elf, 'iVP9UpdateSeqHeader') + 0x3c4,
        'refresh_sequence': show + 0xb0,
        'unchanged_sequence': show + 0x228,
    }
    zig = [sys.executable, '-m', 'ziglang']
    for unit in ('adapter.S', 'vp9.c'):
        subprocess.run([
            *zig, 'cc', '-target', 'arm-freestanding-eabi', '-mcpu=cortex_a7',
            '-marm', '-mfloat-abi=soft', '-mno-unaligned-access', '-Os',
            '-ffreestanding', '-fno-stack-protector', '-fno-sanitize=all',
            '-fno-pic', '-fno-jump-tables', '-Wall', '-Wextra', '-Werror',
            '-c', SOURCE / unit, '-o', unit + '.o',
        ], cwd=directory, check=True)
    # No foreign unwind records: the module's table gets a CANTUNWIND entry.
    (directory / 'layout.ld').write_text(
        'SECTIONS { .text 0x%x : { *(.text .text.*) } '
        '/DISCARD/ : { *(.ARM.exidx* .ARM.extab*) } }\n' % start
        + ''.join(f'{name} = {addr:#x};\n' for name, addr in targets.items())
    )
    subprocess.run([
        *zig, 'ld.lld', '-m', 'armelf', '-T', 'layout.ld', '-e', 'query_vp9',
        'adapter.S.o', 'vp9.c.o', '-o', 'vp9.elf',
    ], cwd=directory, check=True)
    linked = ELFFile(io.BytesIO((directory / 'vp9.elf').read_bytes()))
    text = linked.get_section_by_name('.text')
    if text['sh_addr'] != start or any(
        s['sh_size'] and s['sh_flags'] & 2 and s.name != '.text'
        for s in linked.iter_sections()
    ):
        raise ValueError('Adapter is not self-contained ARM code')
    return text.data(), {name: symbol(linked, name) for *_, name in SITES}


def extend_sections(elf, image, additions):
    # ELF32 ET_REL: preserve every existing section index, local offset and
    # relocation target. Padding belongs to the file, not to the sections.
    sections = list(elf.iter_sections())
    inserts = []
    for name, extra in additions.items():
        section = elf.get_section_by_name(name)
        end = section['sh_offset'] + section['sh_size']
        alignment = max(4, *(s['sh_addralign'] for s in sections if s['sh_offset'] >= end))
        inserts.append((end, extra + bytes(-len(extra) % alignment)))

    def moved(offset):
        return offset + sum(len(data) for at, data in inserts if at <= offset)

    table = elf['e_shoff']
    struct.pack_into('<I', image, 32, moved(table))
    for index, section in enumerate(sections):
        struct.pack_into('<II', image, table + index * elf['e_shentsize'] + 16,
                         moved(section['sh_offset']),
                         section['sh_size'] + len(additions.get(section.name, b'')))
    for at, data in sorted(inserts, reverse=True):
        image[at:at] = data


def patch(stock):
    if hashlib.sha256(stock).hexdigest() != STOCK_SHA256:
        raise ValueError('Expected the unmodified TPM171E OC/4718 dtv_driver.ko; refusing other builds')
    elf = ELFFile(io.BytesIO(stock))
    text = elf.get_section_by_name('.text')
    start = text['sh_size']
    with tempfile.TemporaryDirectory() as tmp:
        code, addresses = build(elf, start, Path(tmp))
    image = bytearray(stock)
    for func, offset, expected, target in SITES:
        pc = symbol(elf, func) + offset
        pos = text['sh_offset'] + pc
        delta = addresses[target] - (pc + 8)
        if struct.unpack_from('<I', stock, pos)[0] != expected:
            raise ValueError(f'Unexpected instruction in {func}')
        if delta % 4 or not -(1 << 25) <= delta < (1 << 25):
            raise ValueError(f'Unreachable ARM target: {target}')
        # Preserve the original condition; B never overwrites LR.
        branch = (expected & 0xf0000000) | 0x0a000000 | ((delta >> 2) & 0xffffff)
        struct.pack_into('<I', image, pos, branch)

    # Do not identify the modified image as the original in diagnostics.
    note = elf.get_section_by_name('.note.gnu.build-id')['sh_offset'] + 16
    digest = hashlib.sha256(image)
    digest.update(code)
    image[note:note + 20] = digest.digest()[:20]
    # This build's symbol 1 is the .text section. ARM EHABI uses PREL31 (42)
    # to mark the start of the new code, so it cannot inherit another frame.
    extend_sections(elf, image, {
        '.text': code,
        '.ARM.exidx': struct.pack('<II', start, 1),
        '.rel.ARM.exidx': struct.pack('<II', elf.get_section_by_name('.ARM.exidx')['sh_size'],
                                     (1 << 8) | 42),
    })
    return image


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('stock', type=Path)
    parser.add_argument('output', type=Path)
    args = parser.parse_args()
    try:
        image = patch(args.stock.read_bytes())
        with args.output.open('xb') as dest:
            dest.write(image)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'{parser.prog}: {error}\n')
    print(f'{hashlib.sha256(image).hexdigest()}  {args.output}')


if __name__ == '__main__':
    main()
