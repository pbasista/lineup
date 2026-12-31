/* Standalone translation between the little-endian ARM decoder and TPV ABIs. */

enum {
    ES_DEPTH = 0x8f4,
    ES_STATIC = 0x93c,
    ES_TRANSFER = 0x95c,
    ES_PRIMARIES = 0x960,
    ES_MATRIX = 0x96c,

    PQ = 16,
    HLG = 18,
    BT2020 = 9,
    BT2020_NCL = 9,
    BT2020_CL = 10,
};

/* Both the decoder's ES array and the VDP result are word-aligned. */
typedef unsigned word __attribute__((__may_alias__));
_Static_assert(sizeof(word) == 4 && __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__,
               "The ES and TPV layouts require little-endian 32-bit words");

static inline unsigned load(const unsigned char *p)
{
    return *(const word *)p;
}

static inline void store(unsigned char *p, unsigned value)
{
    *(word *)p = value;
}

/* Both callers have already selected VP9. Read the current ES, never cache it. */
static inline unsigned hdr_transfer(const unsigned char *es)
{
    if (!es || load(es + ES_DEPTH) != 10 || load(es + ES_PRIMARIES) != BT2020)
        return 0;

    unsigned transfer = load(es + ES_TRANSFER);
    return transfer == PQ || transfer == HLG ? transfer : 0;
}

static inline unsigned hdr_matrix(const unsigned char *es)
{
    unsigned matrix = load(es + ES_MATRIX);
    return matrix == BT2020_NCL || matrix == BT2020_CL ? matrix : 0;
}

unsigned vp9_export(const void *es, void *out)
{
    unsigned char *tpv = out;
    if (!tpv)
        return 0;

    unsigned transfer = hdr_transfer(es);
    if (!transfer)
        return 0;

    unsigned matrix = hdr_matrix(es);
    if (!matrix)
        return 0;

    /* vVDecH265FillHdrForTPV's colour, EOTF and coefficient enums. */
    store(tpv, 1);
    store(tpv + 4, transfer == HLG ? 2 : 0);
    store(tpv + 8, matrix == BT2020_CL ? 1 : 0);

    if (transfer == PQ) {
        const unsigned char *packet = (const unsigned char *)es + ES_STATIC;

        /* OMX supplies the HEVC order: Gx Bx Rx Gy By Ry Wx Wy, 1/50000 each. */
        store(tpv + 12, load(packet));
        store(tpv + 16, load(packet + 4));
        store(tpv + 20, load(packet + 8));
        store(tpv + 24, load(packet + 12));

        /* ES already holds max in nits and min in 0.0001 nits. TPV puts min first. */
        unsigned luminance = load(packet + 16);
        store(tpv + 28, (luminance << 16) | (luminance >> 16));
        store(tpv + 32, load(packet + 20)); /* MaxCLL and MaxFALL, both in nits. */
    } else {
        /* HLG does not use HDR10 static metadata, even if it remains in the ES. */
        store(tpv + 12, 0);
        store(tpv + 16, 0);
        store(tpv + 20, 0);
        store(tpv + 24, 0);
        store(tpv + 28, 0);
        store(tpv + 32, 0);
    }
    return 1;
}

unsigned vp9_gamut(const void *es)
{
    if (!hdr_transfer(es))
        return 0;

    /* Framebuffer sequence colour-space enums consumed by vDrvSetBT2020Sta. */
    unsigned matrix = hdr_matrix(es);
    return matrix == BT2020_NCL ? 2 : matrix == BT2020_CL ? 4 : 0;
}
