/* TPM171E OC/4718, A32. All continuations are in the same module .text.
 * These are branches inside functions, not calls: the original ARM frames
 * already save LR and have 8-byte aligned stacks at both call sites. */
.syntax unified
.arm
.text

/* Only after the stock HEVC search is exhausted. During a handover a
 * lower-numbered VP9 record can still point at the same VDP as HEVC.
 * An empty result is NOT success: Philips interprets transfer zero as PQ. */
.global query_vp9
.type query_vp9, %function
query_vp9:
    mov     r4, #0
1:
    mov     r0, r4
    bl      _VDEC_GetEsInfoKeep
    cmp     r0, #0
    beq     2f
    ldr     r3, [r0, #0x11c]   /* active */
    cmp     r3, #0
    beq     2f
    ldr     r3, [r0, #0x128]   /* codec */
    cmp     r3, #15
    bne     2f
    mov     r0, r4
    bl      _VDEC_Es2Vdp
    uxtb    r0, r0
    cmp     r0, r7
    bne     2f
    mov     r0, r4
    bl      _VDEC_GetEsInfo
    mov     r1, r6
    bl      vp9_export
    cmp     r0, #0
    bne     query_done
2:
    add     r4, r4, #1
    cmp     r4, #4
    blo     1b
    b       query_empty
.size query_vp9, .-query_vp9

/* iVP9UpdateSeqHeader: publish the color mode before the stock FBM
 * sequence-change notification, including clearing it on an SDR switch. */
.global publish_gamut
.type publish_gamut, %function
publish_gamut:
    push    {r3, lr}            /* r3 holds the frame-rate code for FBM */
    mov     r0, r5
    bl      vp9_gamut
    pop     {r3, lr}
    str     r0, [r4, #0xa4]
    mov     r0, r7              /* displaced instruction: FBM group ID */
    b       publish_done
.size publish_gamut, .-publish_gamut

/* vVP9ShowFrameBuffers normally refreshes only on a geometry change.
 * For a reused decoder compare ES metadata to the last published FBM
 * header. r3 and ip are live; only r0-r2 are scratch. No work on pixels. */
.macro changed es_offset, fb_offset
    ldr     r0, [r5, #\es_offset]
    ldr     r1, [r8, #\fb_offset]
    cmp     r0, r1
    bne     refresh_sequence
.endm

.global check_sequence
.type check_sequence, %function
check_sequence:
    ldr     r0, [r5, #0x95c]
    ldr     r1, [r8, #0xe0]
    bic     r2, r0, #2          /* PQ (16) or HLG (18) */
    cmp     r2, #16
    beq     1f
    bic     r2, r1, #2
    cmp     r2, #16
    beq     refresh_sequence    /* leaving HDR */
    b       unchanged_sequence
1:
     cmp     r0, r1
     bne     refresh_sequence
     mov     r2, r0
     /* ES depth is stale until iVP9UpdateSeqHeader publishes it. */
     ldr     r0, [r4, #0x20]
     ldrb    r1, [r8, #0xa1]
     cmp     r0, #0
     moveq   r0, #8
     movne   r0, #10
     cmp     r0, r1
     bne     refresh_sequence
     changed 0x960, 0xe4         /* primaries */
    changed 0x96c, 0xf0         /* matrix */
    changed 0x970, 0xf4         /* range */
    cmp     r2, #16
    bne     unchanged_sequence
    /* The six mastering/light-level words apply only to PQ. */
    .irp offset, 0, 4, 8, 12, 16, 20
        changed (0x93c+\offset), (0xf8+\offset)
    .endr
    b       unchanged_sequence
.size check_sequence, .-check_sequence
