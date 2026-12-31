#!/usr/bin/env python3
"""Run with: python test_patch.py original.ko patched.ko (pyelftools, Unicorn 2)."""

import argparse
import struct
import unittest

from elftools.elf.elffile import ELFFile
from unicorn import UC_ARCH_ARM, UC_HOOK_CODE, UC_MODE_ARM, Uc, UcError
from unicorn.arm_const import (
    UC_ARM_REG_CPSR, UC_ARM_REG_LR, UC_ARM_REG_PC, UC_ARM_REG_SP,
    UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2, UC_ARM_REG_R3,
    UC_ARM_REG_R4, UC_ARM_REG_R5, UC_ARM_REG_R6, UC_ARM_REG_R7,
    UC_ARM_REG_R8, UC_ARM_REG_R9, UC_ARM_REG_R10, UC_ARM_REG_R11,
    UC_ARM_REG_R12, UC_CPU_ARM_CORTEX_A9,
)

TEXT, HOOKS, DATA, STACK = 0x01000000, 0x02000000, 0x03000000, 0x04000000
RETURN = HOOKS + 0xFF0
STACK_TOP = STACK + 0x8000
ARGS = UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2, UC_ARM_REG_R3
SAVED = (UC_ARM_REG_R4, UC_ARM_REG_R5, UC_ARM_REG_R6, UC_ARM_REG_R7,
         UC_ARM_REG_R8, UC_ARM_REG_R9, UC_ARM_REG_R10, UC_ARM_REG_R11)

VDEC_INFO, DECODER, FB_IDS = DATA, DATA + 0x4000, DATA + 0x11000
SEQ, OUT = DATA + 0x12000, DATA + 0x13010
PICTURE, FRAME = DATA + 0x13200, DATA + 0x13300
INFO_PTR, VDP_CHANNELS, HEVC_PTRS = DATA + 0x14000, DATA + 0x14100, DATA + 0x14200
VPUSH, PACKET = DATA + 0x15000, DATA + 0x15100
PQ_ENABLE, PQ_STATE, PQ_PREV, GAMUT = (DATA + n for n in (0x16000, 0x16100, 0x16200, 0x16300))
HEVC_DEC, HEVC_SPS = DATA + 0x20000, DATA + 0x60000
FRAME_INDEX, FB_ID = 3, 11
SEQ_BYTES = 0x120

GET = 'VDEC_GetHdrMetaData'
VDP_GET = 'VDP_GetHDRMetaData'
PUBLISH = 'iVP9UpdateSeqHeader'
SHOW = 'vVP9ShowFrameBuffers'
SHOW_UPDATE_END = 0x228  # Update and skip paths rejoin before frame processing.
HEVC_GET = 'vVDecH265GetParam'
PQ_UPDATE = 'pqsoccontrolR_vfeat_updateMetadata'
PQ_NOTIFY = 'pqsoccontrolP_ntf_onHDRMetadataChanged'
SET_GAMUT, GET_GAMUT = 'vDrvSetBT2020Sta', 'vDrvGetBT2020Sta'
SET_FORMAT, SET_STATIC = '_VPUSH_SetHDR10Info', '_VPUSH_SetHDR10MetadataInfo'
PATCH_SITES = {GET: 0x44, PUBLISH: 0x3C0, SHOW: 0xAC}

# Only these ARM functions execute. Bind their hardware/kernel dependencies,
# but keep the decoder setters, HEVC exporter, VDP copy and PQ decisions in ARM.
FUNCTIONS = (GET, VDP_GET, PUBLISH, HEVC_GET, 'vVDecH265FillHdrForTPV',
             SET_FORMAT, SET_STATIC, 'VDEC_SetMMParam', PQ_UPDATE, PQ_NOTIFY, SET_GAMUT, GET_GAMUT,
             '_VDEC_GetEsInfo', '_VDEC_GetEsInfoKeep', '_VDEC_Es2Vdp', '__aeabi_uidiv')
HOOK_NAMES = ('__gnu_mcount_nc', '__memzero', 'memcpy', 'bDrvVideoSignalStatus',
              'VDP_IsLog', 'VDEC_IsLog', 'VDecPrintf', 'FBM_GetFrameBufferSeqHdr',
              'FBM_SetSeqChgFbId', 'FBM_SetFrameBufferFlag', 'FBM_GetFrameBufferPicHdr',
              '_VDEC_GetInfo', 'printk', 'NPTV_IsLog', 'bGetSignalType',
              'pqsoccontrolR_vfeat_setHdrMode')
HOOK_ADDRESSES = {name: HOOKS + 4 * i for i, name in enumerate(HOOK_NAMES)}
# Literal pool slots holding pointers to disjoint, synthetic kernel globals.
LITERALS = {
    ('_VDEC_GetEsInfo', 0x78): INFO_PTR,
    ('_VDEC_GetEsInfoKeep', 0x80): INFO_PTR,
    (VDP_GET, 0x1C4): VDP_CHANNELS,
    (VDP_GET, 0x1C8): VDP_CHANNELS + 0x20,
    ('vVDecH265FillHdrForTPV', 0x14C): HEVC_PTRS,
    (HEVC_GET, 0x1B4): HEVC_PTRS,
    (PQ_UPDATE, 0x258): PQ_ENABLE,
    (PQ_NOTIFY, 0x25C): PQ_STATE,
    (PQ_NOTIFY, 0x260): PQ_PREV,
    (SET_GAMUT, 0xC8): GAMUT,
    (GET_GAMUT, 0x20): GAMUT,
}

PQ, HLG, SDR = 16, 18, 1
VP9, HEVC = 15, 14
# Gx Bx Rx Gy By Ry Wx Wy, maximum nits, minimum in 0.0001 nits, CLL, FALL.
MASTER = (8500, 6550, 35400, 39850, 2300, 14600, 15635, 16450, 400, 7, 812, 213)
HDR = struct.Struct('<III12H')
SENTINEL = b'\xA7' * 0x60


def expected_hdr(transfer, matrix, mastering=MASTER):
    if transfer == HLG:
        fields = (0,) * 12
    else:
        fields = (*mastering[:8], mastering[9], mastering[8], *mastering[10:])
    return HDR.pack(1, 0 if transfer == PQ else 2, matrix - 9, *fields)


def word(data, offset=0):
    return struct.unpack_from('<I', data, offset)[0]


class Image:
    def __init__(self, path):
        with open(path, 'rb') as stream:
            elf = ELFFile(stream)
            if not (elf.little_endian and elf['e_machine'] == 'EM_ARM'
                    and elf['e_type'] == 'ET_REL'):
                raise ValueError(f'{path}: expected a little-endian ARM relocatable module')
            text_index = elf.get_section_index('.text')
            symtab = elf.get_section_by_name('.symtab')
            symbols = {sym.name: sym for sym in symtab.iter_symbols()
                       if sym['st_shndx'] == text_index and sym['st_info']['type'] == 'STT_FUNC'}
            self.entries = {name: TEXT + symbols[name]['st_value']
                            for name in (*FUNCTIONS, SHOW)}
            self.text = elf.get_section(text_index).data()
            rel = elf.get_section_by_name('.rel.text')
            self.relocations = rel.data()
            self.code = self.relocate(elf.get_section(rel['sh_link']), symbols, text_index)

    def relocate(self, symtab, symbols, text_index):
        code = bytearray(self.text)
        functions = [(symbols[name]['st_value'], symbols[name]['st_size']) for name in FUNCTIONS]
        functions.append((symbols[SHOW]['st_value'], SHOW_UPDATE_END))
        literals = {self.entries[name] - TEXT + offset: address
                    for (name, offset), address in LITERALS.items()}
        # The exact ELF32 build has ~243k relocations, nearly all unrelated.
        pages = {page for start, size in functions
                 for page in range(start >> 12, ((start + size) >> 12) + 1)}
        for offset, info in struct.iter_unpack('<II', self.relocations):
            if offset not in literals and (offset >> 12 not in pages or not any(
                    start <= offset < start + size for start, size in functions)):
                continue
            sym = symtab.get_symbol(info >> 8)
            kind = info & 0xFF
            original = word(code, offset)
            if offset in literals:
                if kind != 2:  # R_ARM_ABS32
                    raise ValueError(f'.text+{offset:#x}: expected a pointer literal')
                result = literals.pop(offset)
            elif kind == 2:
                # Relocate the stock ARM switch tables; logging strings aren't read.
                if sym['st_shndx'] != text_index:
                    continue
                result = TEXT + sym['st_value'] + original
            elif kind in (1, 27, 28, 29):  # R_ARM_PC24 / PLT32 / CALL / JUMP24
                target = HOOK_ADDRESSES.get(sym.name)
                if target is None:
                    if sym['st_shndx'] != text_index:
                        raise ValueError(f'.text+{offset:#x}: unbound call to {sym.name}')
                    target = TEXT + sym['st_value']
                addend = ((original & 0xFFFFFF) ^ 0x800000) - 0x800000
                disp = target + 4 * addend - (TEXT + offset)
                if disp % 4 or not -(1 << 25) <= disp < 1 << 25:
                    raise ValueError(f'.text+{offset:#x}: invalid ARM branch displacement')
                result = (original & 0xFF000000) | ((disp // 4) & 0xFFFFFF)
            else:
                raise ValueError(f'.text+{offset:#x}: unsupported ARM relocation {kind}')
            struct.pack_into('<I', code, offset, result)
        if literals:
            raise ValueError(f'missing data relocations at .text offsets {list(literals)}')
        return bytes(code)


class Machine:
    def __init__(self, image):
        self.uc = Uc(UC_ARCH_ARM, UC_MODE_ARM)
        self.uc.ctl_set_cpu_model(UC_CPU_ARM_CORTEX_A9)
        self.uc.mem_map(TEXT, (len(image.code) + 0xFFF) & ~0xFFF)
        self.uc.mem_write(TEXT, image.code)
        self.uc.mem_map(HOOKS, 0x1000)
        self.uc.mem_map(DATA, 0x61000)
        self.uc.mem_map(STACK, 0x8000)
        self.uc.hook_add(UC_HOOK_CODE, self.hook, begin=HOOKS, end=HOOKS + 0xFFF)
        self.entries = image.entries
        self.events = []
        self.signal_status = 3
        self.write_words(INFO_PTR, VDEC_INFO)
        self.uc.mem_write(VDP_CHANNELS + 5, b'\x05')
        self.uc.mem_write(VDP_CHANNELS + 0x20 + 5, b'\x06')
        self.write_words(DECODER + 0x20, 1)  # 10-bit VP9 profile
        self.write_words(DECODER + 0xCE60, FB_IDS)
        self.uc.mem_write(DECODER + 0xCE68, b'\x02')
        self.write_words(FB_IDS, 0x1200 | FRAME_INDEX, 0x3400 | FB_ID)
        self.uc.mem_write(SEQ, b'\x5D' * SEQ_BYTES)

    def write_words(self, address, *values):
        self.uc.mem_write(address, struct.pack(f'<{len(values)}I', *values))

    @staticmethod
    def es(index):
        return VDEC_INFO + 0x980 * index

    def record(self, index, codec=VP9, *, active=True, channel=0):
        keep = VDEC_INFO + 0x2600 + 0x380 * index
        self.uc.mem_write(keep + 0x53, b'\x01')  # map via ES+0x400, not global VDP input routing
        self.write_words(keep + 0x11C, int(active))
        self.write_words(keep + 0x128, codec)
        self.write_words(self.es(index) + 0x400, channel)
        if codec == HEVC:
            self.write_words(keep + 0x350, self.entries[HEVC_GET])
            self.write_words(HEVC_PTRS + 4 * index, HEVC_DEC)
            self.write_words(HEVC_DEC + 0x3B3A0, HEVC_SPS)
            self.write_words(HEVC_SPS + 0x59C, 9)
            self.write_words(HEVC_SPS + 0x5A4, 10)

    def format(self, index, transfer=PQ, *, depth=10, primary=9, matrix=9, mastering=MASTER):
        es = self.es(index)
        self.write_words(es + 0x8F4, depth)
        self.write_words(es + 0x95C, transfer, primary)
        self.write_words(es + 0x96C, matrix, 3)
        self.uc.mem_write(es + 0x93C, struct.pack('<12H', *mastering))

    def hook(self, uc, address, _size, _user_data):
        name = HOOK_NAMES[(address - HOOKS) // 4]
        lr = uc.reg_read(UC_ARM_REG_LR)
        sp = uc.reg_read(UC_ARM_REG_SP)
        if name == '__gnu_mcount_nc':
            # Instrumented stock prologues push LR just for this special call.
            uc.reg_write(UC_ARM_REG_LR, word(uc.mem_read(sp, 4)))
            uc.reg_write(UC_ARM_REG_SP, sp + 4)
            uc.reg_write(UC_ARM_REG_PC, lr)
            return
        r0, r1, r2 = (uc.reg_read(reg) for reg in ARGS[:3])
        result = 0
        if name == '__memzero':
            uc.mem_write(r0, bytes(r1))
        elif name == 'memcpy':
            uc.mem_write(r0, bytes(uc.mem_read(r1, r2)))
            result = r0
        elif name == 'bDrvVideoSignalStatus':
            result = self.signal_status
        elif name == 'bGetSignalType':
            result = 6  # internal video decoder, not HDMI
        elif name == 'FBM_GetFrameBufferSeqHdr':
            self.events.append(('get', r0, sp % 8))
            result = SEQ
        elif name == 'FBM_GetFrameBufferPicHdr':
            result = PICTURE
        elif name == '_VDEC_GetInfo':
            result = VDEC_INFO
        elif name in ('FBM_SetSeqChgFbId', 'FBM_SetFrameBufferFlag'):
            self.events.append((name, r0, r1, sp % 8, word(uc.mem_read(SEQ + 0xA4, 4))))
        for reg in (*ARGS[1:], UC_ARM_REG_R12):
            uc.reg_write(reg, 0xCEFCCAFE)
        uc.reg_write(UC_ARM_REG_R0, result)
        uc.reg_write(UC_ARM_REG_PC, lr)

    def run(self, start, stop):
        try:
            self.uc.emu_start(start, stop, count=5000)
        except UcError as error:
            pc = self.uc.reg_read(UC_ARM_REG_PC)
            raise AssertionError(f'ARM execution failed at {pc:#x}: {error}') from error
        return self.uc.reg_read(UC_ARM_REG_PC)

    def call(self, name, *args):
        saved = tuple(0xB0B01000 + i for i in range(len(SAVED)))
        self.uc.reg_write(UC_ARM_REG_CPSR, 0x13)  # deterministic ARM state
        for reg, value in zip(SAVED, saved):
            self.uc.reg_write(reg, value)
        for reg, value in zip(ARGS, (*args, *([0xDEADBEEF] * (len(ARGS) - len(args))))):
            self.uc.reg_write(reg, value)
        self.uc.reg_write(UC_ARM_REG_SP, STACK_TOP)
        self.uc.reg_write(UC_ARM_REG_LR, RETURN)
        if self.run(self.entries[name], RETURN) != RETURN:
            raise AssertionError(f'{name} did not return')
        if self.uc.reg_read(UC_ARM_REG_SP) != STACK_TOP:
            raise AssertionError(f'{name} did not restore SP')
        if tuple(self.uc.reg_read(reg) for reg in SAVED) != saved:
            raise AssertionError(f'{name} corrupted a callee-saved register')
        return self.uc.reg_read(UC_ARM_REG_R0)

    def query(self, channel, name=GET):
        size = HDR.size if name == GET else 0x4C
        self.uc.mem_write(OUT - 8, SENTINEL)
        result = self.call(name, channel, OUT)
        output = bytes(self.uc.mem_read(OUT - 8, len(SENTINEL)))
        if output[:8] != SENTINEL[:8] or output[8 + size:] != SENTINEL[8 + size:]:
            raise AssertionError(f'{name} wrote outside its {size}-byte result')
        return result, output[8:8 + size]


class PatchTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not hasattr(cls, 'stock'):
            raise unittest.SkipTest('Run test_patch.py with the original and modified modules')

    def test_patch_layout(self):
        stock, patch = self.stock, self.patch
        self.assertEqual(stock.entries, patch.entries)
        self.assertGreater(len(patch.text), len(stock.text))
        self.assertEqual(stock.relocations, patch.relocations)
        start = 0
        for offset in sorted(stock.entries[name] - TEXT + n for name, n in PATCH_SITES.items()):
            self.assertEqual(stock.text[start:offset], patch.text[start:offset])
            self.assertNotEqual(stock.text[offset:offset + 4], patch.text[offset:offset + 4])
            start = offset + 4
        self.assertEqual(stock.text[start:], patch.text[start:len(stock.text)])

    def test_filters_records_and_non_hdr(self):
        vm = Machine(self.patch)
        cases = (
            ('inactive', {'active': False}, {}),
            ('other codec', {'codec': 13}, {}),
            ('wrong channel', {'channel': 1}, {}),
            ('SDR', {}, {'transfer': SDR}),
            ('unspecified CICP', {}, {'transfer': 0, 'primary': 0, 'matrix': 0}),
            ('wrong depth', {}, {'depth': 8}),
            ('wrong primaries', {}, {'primary': 1}),
            ('wrong matrix', {}, {'matrix': 1}),
        )
        for name, record, fmt in cases:
            with self.subTest(name=name):
                vm.record(0, **record)
                vm.format(0, **fmt)
                self.assertEqual(vm.query(0), (0, SENTINEL[:HDR.size]))

    def test_pq_output_and_stock_baseline(self):
        for image, patched in ((self.stock, False), (self.patch, True)):
            vm = Machine(image)
            vm.record(0)
            for matrix in (9, 10):
                with self.subTest(patched=patched, matrix=matrix):
                    vm.format(0, matrix=matrix)
                    before = vm.uc.mem_read(vm.es(0), 0x980)
                    expected = ((1, expected_hdr(PQ, matrix)) if patched
                                else (0, SENTINEL[:HDR.size]))
                    self.assertEqual(vm.query(0), expected)
                    self.assertEqual(vm.uc.mem_read(vm.es(0), 0x980), before)

    def test_multiple_records_and_public_vdp_output(self):
        vm = Machine(self.patch)
        for index, active, channel, transfer in (
                (0, True, 1, SDR), (1, True, 0, PQ), (2, False, 1, PQ), (3, True, 1, HLG)):
            vm.record(index, active=active, channel=channel)
            vm.format(index, transfer)
        self.assertEqual(vm.query(1), (1, expected_hdr(HLG, 9)))
        self.assertEqual(vm.query(0), (1, expected_hdr(PQ, 9)))
        for channel, transfer in ((0, PQ), (1, HLG)):
            with self.subTest(channel=channel):
                self.assertEqual(vm.query(channel, VDP_GET),
                                 (1, struct.pack('<II', channel, 2) + bytes(32)
                                  + expected_hdr(transfer, 9)))
        vm.signal_status = 2
        result, output = vm.query(1, VDP_GET)
        self.assertEqual((result, word(output, 4)), (1, 0))

    def test_hevc_unchanged(self):
        # Both records can target the same output during a stream handover.
        for image in (self.stock, self.patch):
            for hevc, vp9 in ((0, 1), (1, 0)):
                vm = Machine(image)
                vm.record(hevc, HEVC)
                vm.record(vp9)
                vm.uc.mem_write(PQ_ENABLE + 1, b'\x01')
                for transfer, other, mode in ((PQ, HLG, 1), (HLG, PQ, 2)):
                    vm.format(vp9, other)
                    vm.write_words(vm.es(hevc) + 0x930, transfer)
                    mastering = MASTER if transfer == PQ else (0,) * 12
                    vm.write_words(HEVC_DEC + 0x390FC, *mastering[:10])
                    vm.write_words(HEVC_DEC + 0x39128, *mastering[10:])
                    self.assertEqual(vm.query(0), (1, expected_hdr(transfer, 10)))
                    vm.call(PQ_UPDATE, vm.signal_status)
                    self.assertEqual(vm.uc.mem_read(PQ_STATE + 0x7C, 1)[0], mode)

    def test_philips_mode_and_gamut(self):
        # OC/4718 MtkOmxVdec::setHDR10Info converts Android R/P/M/T
        # 2/6/5/6 and 2/6/5/7 to the eight-word packets below. Go through
        # the stock setters rather than seeding decoded ES fields by hand.
        for image in (self.stock, self.patch):
            vm = Machine(image)
            vm.record(1)
            vm.uc.mem_write(VPUSH + 0x14, b'\x01')
            vm.uc.mem_write(DECODER + 0xCE68, b'\x01')
            vm.uc.mem_write(PQ_ENABLE + 1, b'\x01')
            vm.write_words(vm.es(1) + 0x1B0, 3000)
            vm.write_words(SEQ + 0xA4, 0)
            vm.uc.mem_write(PACKET, struct.pack('<12H', *MASTER))
            self.assertEqual(vm.call(SET_STATIC, VPUSH, PACKET), 1)
            for transfer, primary, matrix, mode, gamut in (
                    (PQ, 9, 9, 1, 2), (HLG, 9, 9, 2, 2), (6, 1, 1, 0, 0),
                    (PQ, 9, 10, 1, 1)):
                with self.subTest(stock=image is self.stock, transfer=transfer, matrix=matrix):
                    vm.write_words(PACKET, 0, 0, transfer, primary, 0, 0, matrix, 3)
                    self.assertEqual(vm.call(SET_FORMAT, VPUSH, PACKET), 1)
                    self.assertEqual(vm.call(PUBLISH, DECODER, 3840, 2160), 0)
                    # Pass the published colour byte as the stock VDP does.
                    vm.call(SET_GAMUT, vm.uc.mem_read(SEQ + 0xA4, 1)[0])
                    if image is self.patch and mode:
                        self.assertEqual(vm.query(0), (1, expected_hdr(transfer, matrix)))
                    vm.call(PQ_UPDATE, vm.signal_status)
                    observed = vm.uc.mem_read(PQ_STATE + 0x7C, 1)[0], vm.call(GET_GAMUT)
                    self.assertEqual(observed, (0, 0) if image is self.stock else (mode, gamut))
            vm.signal_status = 2
            vm.call(PQ_UPDATE, vm.signal_status)
            self.assertEqual(vm.uc.mem_read(PQ_STATE + 0x7C, 1)[0], 0)

    def test_show_refreshes_public_hdr_without_resize(self):
        vm = Machine(self.patch)
        index, channel = 2, 1
        es = vm.es(index)
        vm.record(index, channel=channel)
        vm.write_words(es + 0x1B0, 3000)
        vm.write_words(FRAME, FRAME_INDEX, 0)
        vm.write_words(DECODER + 0x14, 3840, 2160)
        dimensions = struct.pack('<HH', 3840, 2160)
        vm.uc.mem_write(SEQ + 0x28, dimensions)
        vm.write_words(SEQ + 0xE0, SDR, 1)
        vm.write_words(SEQ + 0xF0, 1, 3)

        show = vm.entries[SHOW]
        for transfer, primary, matrix, gamut in ((PQ, 9, 9, 2), (HLG, 9, 9, 2), (SDR, 1, 1, 0)):
            vm.format(index, transfer, primary=primary, matrix=matrix)
            hdr = bytes(HDR.size) if transfer == SDR else expected_hdr(transfer, matrix)
            public = struct.pack('<II', channel, 0 if transfer == SDR else 2) + bytes(32) + hdr
            for repeated in (False, True):
                with self.subTest(transfer=transfer, repeated=repeated):
                    vm.events.clear()
                    vm.uc.reg_write(UC_ARM_REG_CPSR, 0x13)
                    vm.uc.reg_write(UC_ARM_REG_SP, STACK_TOP)
                    vm.uc.reg_write(UC_ARM_REG_LR, RETURN)
                    vm.uc.reg_write(UC_ARM_REG_R0, DECODER)
                    vm.uc.reg_write(UC_ARM_REG_R1, FRAME)
                    self.assertEqual(vm.run(show, show + SHOW_UPDATE_END), show + SHOW_UPDATE_END)

                    # The show prologue always fetches the sequence header. Only a
                    # refresh calls iVP9UpdateSeqHeader and notifies FBM.
                    lookup = ('get', FRAME_INDEX, 0)
                    updates = [] if repeated else [
                        lookup,
                        ('FBM_SetSeqChgFbId', FRAME_INDEX, FB_ID, 0, gamut),
                        ('FBM_SetFrameBufferFlag', FRAME_INDEX, 4, 0, gamut),
                    ]
                    self.assertEqual(vm.events, [lookup, *updates])
                    self.assertEqual(vm.uc.mem_read(SEQ + 0x28, 4), dimensions)
                    self.assertEqual(word(vm.uc.mem_read(SEQ + 0xC0, 4)), transfer)
                    self.assertEqual(word(vm.uc.mem_read(es + 0x930, 4)), transfer)
                    self.assertEqual(vm.uc.mem_read(SEQ + 0xD8, 0x20),
                                     vm.uc.mem_read(es + 0x954, 0x20))
                    self.assertEqual(vm.uc.mem_read(SEQ + 0xF8, 0x18), struct.pack('<12H', *MASTER))
                    self.assertEqual(vm.query(channel, VDP_GET), (1, public))

    def test_gamut_at_publication_and_reuse(self):
        stock, patched = Machine(self.stock), Machine(self.patch)
        for transfer, matrix, gamut in ((PQ, 9, 2), (PQ, 10, 4), (HLG, 9, 2), (SDR, 1, 0)):
            with self.subTest(transfer=transfer, matrix=matrix):
                for vm in (stock, patched):
                    vm.format(2, transfer, matrix=matrix)
                    vm.write_words(vm.es(2) + 0x1B0, 3000)
                    vm.events.clear()
                    self.assertEqual(vm.call(PUBLISH, DECODER, 3840, 2160), 0)
                self.assertEqual(patched.events, [
                    ('get', FRAME_INDEX, 0),
                    ('FBM_SetSeqChgFbId', FRAME_INDEX, FB_ID, 0, gamut),
                    ('FBM_SetFrameBufferFlag', FRAME_INDEX, 4, 0, gamut),
                ])
                original_seq = stock.uc.mem_read(SEQ, SEQ_BYTES)
                expected_seq = original_seq[:0xA4] + struct.pack('<I', gamut) + original_seq[0xA8:]
                self.assertEqual(patched.uc.mem_read(SEQ, SEQ_BYTES), expected_seq)
                self.assertEqual(patched.uc.mem_read(patched.es(2), 0x980),
                                 stock.uc.mem_read(stock.es(2), 0x980))

    def test_change_without_resize(self):
        vm = Machine(self.patch)
        start = vm.entries[SHOW]
        # Stop just before the stock update/skip blocks: no FBM emulation on this path.
        stops = {start + 0xB0: True, start + 0x228: False}
        stop_at = []

        def stop(uc, pc, _size, _user_data):
            stop_at.append(stops[pc])
            uc.emu_stop()

        for pc in stops:
            vm.uc.hook_add(UC_HOOK_CODE, stop, begin=pc, end=pc)
        cases = (
            # Old/new transfer, primary, matrix, static change, old depth, profile, refresh.
            (PQ, HLG, 9, 9, False, 10, 1, True),
            (PQ, SDR, 9, 9, False, 10, 1, True),
            (SDR, PQ, 9, 9, False, 10, 1, True),
            (PQ, PQ, 9, 9, True, 10, 1, True),
            (PQ, PQ, 1, 9, False, 10, 1, True),
            (PQ, PQ, 9, 10, False, 10, 1, True),
            (HLG, HLG, 9, 9, True, 10, 1, False),
            (PQ, PQ, 9, 9, False, 8, 1, True),
            (PQ, PQ, 9, 9, False, 10, 0, True),
            (PQ, PQ, 9, 9, False, 8, 0, False),
            (PQ, PQ, 9, 9, False, 10, 1, False),
            (HLG, HLG, 9, 9, False, 8, 1, True),
            (HLG, HLG, 9, 9, False, 10, 0, True),
            (HLG, HLG, 9, 9, False, 8, 0, False),
            (HLG, HLG, 9, 9, False, 10, 1, False),
            (SDR, SDR, 9, 9, False, 8, 1, False),
            (SDR, SDR, 9, 9, False, 10, 0, False),
            (SDR, SDR, 9, 9, False, 10, 1, False),
        )
        for old, new, primary, matrix, static_change, old_depth, profile, changed in cases:
            with self.subTest(old=old, new=new, primary=primary, matrix=matrix,
                              static_change=static_change, old_depth=old_depth, profile=profile):
                # ES and FBM still describe the previous sequence until publication.
                vm.format(2, new, depth=old_depth, primary=primary, matrix=matrix)
                vm.write_words(DECODER + 0x20, profile)
                vm.uc.mem_write(SEQ + 0xA1, bytes([old_depth]))
                vm.write_words(SEQ + 0xE0, old, 9)
                vm.write_words(SEQ + 0xF0, 9, 3)
                static = (*MASTER[:-1], MASTER[-1] + int(static_change))
                vm.uc.mem_write(SEQ + 0xF8, struct.pack('<12H', *static))
                sequence = vm.uc.mem_read(SEQ, SEQ_BYTES)
                es = vm.uc.mem_read(vm.es(2), 0x980)
                stop_at.clear()
                values = (DECODER, vm.es(2), 0x660066, 0x770077, SEQ, 0x990099,
                          0xAA00AA, 0xBB00BB)
                vm.uc.reg_write(UC_ARM_REG_CPSR, 0x13)
                vm.uc.reg_write(UC_ARM_REG_SP, STACK_TOP)
                vm.uc.reg_write(UC_ARM_REG_R3, 0xCE68)
                vm.uc.reg_write(UC_ARM_REG_R12, 0)
                for reg, value in zip(SAVED, values):
                    vm.uc.reg_write(reg, value)
                vm.run(start + 0xA0, RETURN)
                self.assertEqual(stop_at, [changed])
                self.assertEqual(tuple(vm.uc.reg_read(reg) for reg in SAVED), values)
                self.assertEqual(vm.uc.reg_read(UC_ARM_REG_SP), STACK_TOP)
                self.assertEqual(vm.uc.mem_read(SEQ, SEQ_BYTES), sequence)
                self.assertEqual(vm.uc.mem_read(vm.es(2), 0x980), es)
                if changed:
                    self.assertEqual(vm.uc.reg_read(UC_ARM_REG_R3), 0xCE68)
                    self.assertEqual(vm.uc.reg_read(UC_ARM_REG_R12), 0)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('original')
    parser.add_argument('patched')
    args = parser.parse_args()
    PatchTests.stock = Image(args.original)
    PatchTests.patch = Image(args.patched)
    unittest.main(argv=[__file__], verbosity=2)
