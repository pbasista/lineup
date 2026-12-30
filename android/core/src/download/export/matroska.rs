use std::{
    fs::File,
    io::{self, BufWriter, Seek, SeekFrom, Write},
};

use super::{Codec, MAX_CODEC_PRIVATE, invalid};

const INFO: u32 = 0x1549_a966;
const TRACKS: u32 = 0x1654_ae6b;
const CLUSTER: u32 = 0x1f43_b675;
const CUES: u32 = 0x1c53_bb6b;
const VINT_MARK: u64 = 1 << 56;

pub(super) struct Track {
    pub codec: Codec,
    pub duration_us: u64,
    pub private: Vec<u8>,
    pub parameters: Parameters,
}

pub(super) enum Parameters {
    Picture {
        width: u64,
        height: u64,
        standard: i64,
        range: i64,
        transfer: i64,
    },
    Sound {
        sample_rate: u64,
        channels: u64,
    },
}

pub(super) struct Writer<W: Write> {
    out: BufWriter<W>,
    // Stream cue records to disk rather than retaining one per video keyframe.
    cues: BufWriter<File>,
    segment: u64,
    seek: u64,
    info: u64,
    tracks: u64,
    duration_us: u64,
    last_time_us: u64,
    cluster: Option<Cluster>,
    last_cue: Option<u64>,
    length_prefixed_video: bool,
}

struct Cluster {
    offset: u64,
    payload: u64,
    time: u64,
}

impl<W: Write + Seek> Writer<W> {
    pub(super) fn new(out: W, cues: File, video: &Track, audio: &Track) -> io::Result<Self> {
        let mut out = BufWriter::with_capacity(64 * 1024, out);
        master(&mut out, 0x1a45_dfa3, |header| {
            uint(header, 0x4286, 1)?; // EBMLVersion
            uint(header, 0x42f7, 1)?; // EBMLReadVersion
            uint(header, 0x42f2, 4)?; // EBMLMaxIDLength
            uint(header, 0x42f3, 8)?; // EBMLMaxSizeLength
            element(header, 0x4282, b"matroska")?;
            uint(header, 0x4287, 4)?; // DocTypeVersion
            uint(header, 0x4285, 2) // DocTypeReadVersion
        })?;
        let segment = start(&mut out, 0x1853_8067)?;
        let seek = out.stream_position()?;
        seek_head(&mut out, 0, 0, 0)?;
        let info = out.stream_position()?;
        let duration_us = video.duration_us.max(audio.duration_us);
        write_info(&mut out, duration_us)?;
        let tracks = out.stream_position()?;
        let track_data = start(&mut out, TRACKS)?;
        track(&mut out, video, 1)?;
        track(&mut out, audio, 2)?;
        end(&mut out, track_data)?;
        Ok(Self {
            out,
            cues: BufWriter::new(cues),
            segment,
            seek,
            info,
            tracks,
            duration_us,
            last_time_us: 0,
            cluster: None,
            last_cue: None,
            length_prefixed_video: matches!(video.codec, Codec::Avc | Codec::Hevc),
        })
    }

    pub(super) fn sample(
        &mut self,
        time_us: u64,
        picture: bool,
        sync: bool,
        data: &mut [u8],
    ) -> io::Result<()> {
        self.last_time_us = self.last_time_us.max(time_us);
        let time = time_us / 1000;
        let mut relative = self
            .cluster
            .as_ref()
            .map_or(0, |cluster| time as i64 - cluster.time as i64);
        let key = picture && sync;
        if self.cluster.is_none() || !(-30_000..=30_000).contains(&relative) || key && relative != 0
        {
            if let Some(cluster) = self.cluster.take() {
                end(&mut self.out, cluster.payload)?;
            }
            let offset = self.out.stream_position()? - self.segment;
            let payload = start(&mut self.out, CLUSTER)?;
            self.cluster = Some(Cluster {
                offset,
                payload,
                time,
            });
            relative = 0;
            uint(&mut self.out, 0xe7, time)?;
        }
        // Keyframe presentation times normally ascend. Don't emit duplicate or
        // backward entries for timestamp discontinuities; the index stays ordered.
        if key && self.last_cue.is_none_or(|last| time > last) {
            cue(&mut self.cues, time, self.cluster.as_ref().unwrap().offset)?;
            self.last_cue = Some(time);
        }
        if picture && self.length_prefixed_video {
            nal_lengths(data)?;
        }
        header(&mut self.out, 0xa3, data.len() as u64 + 4)?; // SimpleBlock
        let [hi, lo] = (relative as i16).to_be_bytes();
        self.out.write_all(&[
            if picture { 0x81 } else { 0x82 },
            hi,
            lo,
            if !picture || key { 0x80 } else { 0 },
        ])?;
        self.out.write_all(data)
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        if let Some(cluster) = self.cluster {
            end(&mut self.out, cluster.payload)?;
        }
        let cues = self.out.stream_position()?;
        let mut index = self.cues.into_inner().map_err(|error| error.into_error())?;
        let length = index.stream_position()?;
        index.rewind()?;
        header(&mut self.out, CUES, length)?;
        io::copy(&mut index, &mut self.out)?;
        end(&mut self.out, self.segment)?;
        self.out.seek(SeekFrom::Start(self.seek))?;
        seek_head(
            &mut self.out,
            self.info - self.segment,
            self.tracks - self.segment,
            cues - self.segment,
        )?;
        if self.duration_us < self.last_time_us {
            self.out.seek(SeekFrom::Start(self.info))?;
            write_info(&mut self.out, self.last_time_us)?;
        }
        self.out.flush()
    }
}

fn write_info(out: &mut impl Write, duration_us: u64) -> io::Result<()> {
    master(out, INFO, |info| {
        decimal(info, 0x4489, duration_us as f64 / 1000.0)?;
        element(info, 0x4d80, b"LineUp")?;
        element(info, 0x5741, b"LineUp")
    })
}

fn track(out: &mut (impl Write + Seek), track: &Track, number: u64) -> io::Result<()> {
    let payload = start(out, 0xae)?;
    uint(out, 0xd7, number)?;
    uint(out, 0x73c5, number)?;
    uint(out, 0x83, number)?;
    uint(out, 0x9c, 0)?; // FlagLacing
    let codec: &[u8] = match track.codec {
        Codec::Avc => b"V_MPEG4/ISO/AVC",
        Codec::Hevc => b"V_MPEGH/ISO/HEVC",
        Codec::Av1 => b"V_AV1",
        Codec::Vp8 => b"V_VP8",
        Codec::Vp9 => b"V_VP9",
        Codec::Opus => {
            if let Some(delay) = track.private.get(10..12) {
                let delay = u16::from_le_bytes(delay.try_into().unwrap()) as u64;
                uint(out, 0x56aa, delay * 1_000_000_000 / 48_000)?;
            }
            uint(out, 0x56bb, 80_000_000)?;
            b"A_OPUS"
        }
        Codec::Vorbis => b"A_VORBIS",
        Codec::Aac => b"A_AAC",
    };
    element(out, 0x86, codec)?;
    if !track.private.is_empty() {
        element(out, 0x63a2, &track.private)?;
    }
    match track.parameters {
        Parameters::Picture {
            width,
            height,
            standard,
            range,
            transfer,
        } => master(out, 0xe0, |video| {
            uint(video, 0xb0, width)?;
            uint(video, 0xba, height)?;
            colour(video, standard, range, transfer)
        }),
        Parameters::Sound {
            sample_rate,
            channels,
        } => master(out, 0xe1, |audio| {
            decimal(audio, 0xb5, sample_rate as f64)?;
            uint(audio, 0x9f, channels)
        }),
    }?;
    end(out, payload)
}

fn colour(out: &mut impl Write, standard: i64, range: i64, transfer: i64) -> io::Result<()> {
    // Android MediaFormat color constants, mapped to Matroska's H.273 values.
    let (matrix, primaries) = match standard {
        1 => (1, 1), // BT.709
        6 => (9, 9), // BT.2020 non-constant luminance
        _ => (0, 0),
    };
    let range = match range {
        1 => 2, // Full
        2 => 1, // Limited
        _ => 0,
    };
    let transfer = match transfer {
        3 => 1,  // SDR
        6 => 16, // PQ
        7 => 18, // HLG
        _ => 0,
    };
    if matrix == 0 && range == 0 && transfer == 0 {
        return Ok(());
    }
    master(out, 0x55b0, |colour| {
        if matrix != 0 {
            uint(colour, 0x55b1, matrix)?;
            uint(colour, 0x55bb, primaries)?;
        }
        if range != 0 {
            uint(colour, 0x55b9, range)?;
        }
        if transfer != 0 {
            uint(colour, 0x55ba, transfer)?;
        }
        Ok(())
    })
}

pub(super) fn vorbis_private(info: &[u8], setup: &[u8]) -> Vec<u8> {
    // MediaExtractor exposes identification and setup, not the comment packet.
    const COMMENT: &[u8] = b"\x03vorbis\0\0\0\0\0\0\0\0\x01";
    let mut private =
        Vec::with_capacity(3 + info.len() / 255 + info.len() + COMMENT.len() + setup.len());
    private.push(2);
    for size in [info.len(), COMMENT.len()] {
        private.extend(std::iter::repeat_n(255, size / 255));
        private.push((size % 255) as u8);
    }
    private.extend_from_slice(info);
    private.extend_from_slice(COMMENT);
    private.extend_from_slice(setup);
    private
}

/// MediaExtractor yields AVC/HEVC with four-byte Annex B start codes. Matroska
/// needs big-endian lengths instead; convert in place without moving payloads.
fn nal_lengths(data: &mut [u8]) -> io::Result<()> {
    const PREFIX: [u8; 4] = [0, 0, 0, 1];
    if !data.starts_with(&PREFIX) {
        return Err(invalid("Invalid NAL sample"));
    }
    let mut start = 0;
    loop {
        let payload = start + PREFIX.len();
        let next = data[payload..]
            .windows(PREFIX.len())
            .position(|bytes| bytes == PREFIX)
            .map_or(data.len(), |offset| payload + offset);
        if next == payload {
            return Err(invalid("Empty NAL unit"));
        }
        data[start..payload].copy_from_slice(&((next - payload) as u32).to_be_bytes());
        if next == data.len() {
            return Ok(());
        }
        start = next;
    }
}

pub(super) fn mp4_config(
    read: &mut impl FnMut(u64, &mut [u8]) -> io::Result<()>,
    length: u64,
    [first, second]: [[u8; 4]; 2],
    config: [u8; 4],
) -> io::Result<Vec<u8>> {
    let path = [
        *b"moov", *b"trak", *b"mdia", *b"minf", *b"stbl", *b"stsd", first, config,
    ];
    find_box(read, 0, length, &path, second, 0)?
        .ok_or_else(|| invalid("Missing MP4 video configuration"))
}

fn find_box(
    read: &mut impl FnMut(u64, &mut [u8]) -> io::Result<()>,
    mut offset: u64,
    limit: u64,
    path: &[[u8; 4]; 8],
    alternative: [u8; 4],
    depth: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0; 8];
    while limit - offset >= 8 {
        read(offset, &mut header)?;
        let size = u32::from_be_bytes(header[..4].try_into().unwrap());
        let kind: [u8; 4] = header[4..].try_into().unwrap();
        let (size, prelude) = match size {
            0 => (limit - offset, 8),
            1 if limit - offset >= 16 => {
                read(offset + 8, &mut header)?;
                (u64::from_be_bytes(header), 16)
            }
            1 => return Err(invalid("Truncated MP4 extended box size")),
            n => (u64::from(n), 8),
        };
        if size < prelude || size > limit - offset {
            return Err(invalid("Invalid MP4 box"));
        }
        let end = offset + size;
        if kind == path[depth] || depth == 6 && kind == alternative {
            let payload = offset + prelude;
            if depth == path.len() - 1 {
                let size = end - payload;
                if size > 0 && size <= MAX_CODEC_PRIVATE as u64 {
                    let mut data = vec![0; size as usize];
                    read(payload, &mut data)?;
                    return Ok(Some(data));
                }
            } else {
                let padding = match depth {
                    5 => 8,  // stsd FullBox + entry count
                    6 => 78, // VisualSampleEntry
                    _ => 0,
                };
                if end - payload >= padding
                    && let Some(data) =
                        find_box(read, payload + padding, end, path, alternative, depth + 1)?
                {
                    return Ok(Some(data));
                }
            }
        }
        offset = end;
    }
    Ok(None)
}

fn seek_head(out: &mut impl Write, info: u64, tracks: u64, cues: u64) -> io::Result<()> {
    master(out, 0x114d_9b74, |head| {
        for (id, position) in [(INFO, info), (TRACKS, tracks), (CUES, cues)] {
            // Keep each entry the same length when we patch in the final offsets.
            master(head, 0x4dbb, |entry| {
                element(entry, 0x53ab, &id.to_be_bytes())?;
                element(entry, 0x53ac, &position.to_be_bytes())
            })?;
        }
        Ok(())
    })
}

fn cue(out: &mut impl Write, time: u64, offset: u64) -> io::Result<()> {
    let positions_size = 3 + 2 + width(offset);
    header(out, 0xbb, (2 + width(time) + 2 + positions_size) as u64)?;
    uint(out, 0xb3, time)?;
    header(out, 0xb7, positions_size as u64)?;
    uint(out, 0xf7, 1)?;
    uint(out, 0xf1, offset)
}

fn master(
    out: &mut impl Write,
    id: u32,
    write: impl FnOnce(&mut Vec<u8>) -> io::Result<()>,
) -> io::Result<()> {
    let mut data = Vec::new();
    write(&mut data)?;
    element(out, id, &data)
}

fn start(out: &mut (impl Write + Seek), id: u32) -> io::Result<u64> {
    out.write_all(&id.to_be_bytes()[4 - width(u64::from(id))..])?;
    out.write_all(&VINT_MARK.to_be_bytes())?;
    out.stream_position()
}

fn end(out: &mut (impl Write + Seek), payload: u64) -> io::Result<()> {
    let end = out.stream_position()?;
    let length = end - payload;
    if length >= VINT_MARK - 1 {
        return Err(invalid("Matroska segment too large"));
    }
    out.seek(SeekFrom::Start(payload - 8))?;
    out.write_all(&(VINT_MARK | length).to_be_bytes())?;
    out.seek(SeekFrom::Start(end))?;
    Ok(())
}

fn element(out: &mut impl Write, id: u32, data: &[u8]) -> io::Result<()> {
    header(out, id, data.len() as u64)?;
    out.write_all(data)
}

fn decimal(out: &mut impl Write, id: u32, value: f64) -> io::Result<()> {
    element(out, id, &value.to_be_bytes())
}

fn uint(out: &mut impl Write, id: u32, value: u64) -> io::Result<()> {
    element(out, id, &value.to_be_bytes()[8 - width(value)..])
}

fn width(value: u64) -> usize {
    ((u64::BITS - value.leading_zeros()).div_ceil(8) as usize).max(1)
}

fn header(out: &mut impl Write, id: u32, size: u64) -> io::Result<()> {
    out.write_all(&id.to_be_bytes()[4 - width(u64::from(id))..])?;
    let bytes = (1..=8)
        .find(|width| size < (1u64 << (7 * width)) - 1)
        .ok_or_else(|| invalid("Matroska element too large"))?;
    out.write_all(&(size | (1 << (7 * bytes))).to_be_bytes()[8 - bytes..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_head_points_to_cues_even_when_audio_starts_the_first_cluster() {
        let video = Track {
            codec: Codec::Vp9,
            duration_us: 0,
            private: Vec::new(),
            parameters: Parameters::Picture {
                width: 640,
                height: 360,
                standard: 0,
                range: 0,
                transfer: 0,
            },
        };
        let audio = Track {
            codec: Codec::Aac,
            duration_us: 0,
            private: vec![0x12, 0x10],
            parameters: Parameters::Sound {
                sample_rate: 44_100,
                channels: 2,
            },
        };
        let mut file = io::Cursor::new(Vec::new());
        let index = tempfile::tempfile().unwrap();
        let mut writer = Writer::new(&mut file, index, &video, &audio).unwrap();
        writer.sample(500, false, true, &mut [1]).unwrap();
        writer.sample(800, true, true, &mut [2]).unwrap();
        writer.sample(35_500_000, true, true, &mut [3]).unwrap();
        writer.finish().unwrap();

        let file = file.into_inner();
        let segment = locate(&file, &[0x18, 0x53, 0x80, 0x67]) + 12;
        let size = u64::from_be_bytes(file[segment - 8..segment].try_into().unwrap()) & !VINT_MARK;
        assert_eq!(size as usize, file.len() - segment);

        let seek_cues = locate(
            &file,
            &[0x53, 0xab, 0x84, 0x1c, 0x53, 0xbb, 0x6b, 0x53, 0xac, 0x88],
        ) + 10;
        let offset = u64::from_be_bytes(file[seek_cues..seek_cues + 8].try_into().unwrap());
        let cues = &file[segment + offset as usize..];
        assert_eq!(cues[..4], CUES.to_be_bytes());
        assert_eq!(usize::from(cues[4] & 0x7f), cues.len() - 5);
        let mut records = &cues[5..];
        for (time, first_block) in [(0u64, 0x82), (35_500, 0x81)] {
            let time_width = usize::from(records[3] & 0x7f);
            let actual_time = records[4..4 + time_width]
                .iter()
                .fold(0, |n, &b| (n << 8) | u64::from(b));
            assert_eq!(actual_time, time);
            let position = 4 + time_width + 5;
            assert_eq!(records[position], 0xf1);
            let offset_width = usize::from(records[position + 1] & 0x7f);
            let offset = records[position + 2..position + 2 + offset_width]
                .iter()
                .fold(0, |n, &b| (n << 8) | usize::from(b));
            assert_eq!(
                file[segment + offset..segment + offset + 4],
                CLUSTER.to_be_bytes()
            );
            let block = segment + offset + 12 + 2 + time_width;
            assert_eq!(file[block], 0xa3);
            assert_eq!(file[block + 2], first_block);
            records = &records[2 + usize::from(records[1] & 0x7f)..];
        }
        assert!(records.is_empty());
    }

    fn locate(file: &[u8], signature: &[u8]) -> usize {
        file.windows(signature.len())
            .position(|bytes| bytes == signature)
            .unwrap()
    }

    #[test]
    fn avc_sample_replaces_each_annex_b_prefix_with_its_payload_length() {
        let mut sample = [0, 0, 0, 1, 0x67, 0xaa, 0, 0, 0, 1, 0x68];
        nal_lengths(&mut sample).unwrap();
        assert_eq!(sample, [0, 0, 0, 2, 0x67, 0xaa, 0, 0, 0, 1, 0x68]);
        assert!(nal_lengths(&mut [0, 0, 0, 1, 0, 0, 0, 1, 0x68]).is_err());
    }

    #[test]
    fn avc_config_uses_alternate_entry_after_an_extended_box() {
        fn boxed(kind: [u8; 4], pad: usize, data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&((8 + pad + data.len()) as u32).to_be_bytes());
            out.extend_from_slice(&kind);
            out.resize(8 + pad, 0);
            out.extend_from_slice(data);
            out
        }
        let mut file = b"\0\0\0\x01mdat\0\0\0\0\0\0\0\x10".to_vec();
        let config = b"\x01\x64\x00\x1f\xff";
        let mut data = boxed(*b"avcC", 0, config);
        for (kind, pad) in [
            (*b"avc3", 78),
            (*b"stsd", 8),
            (*b"stbl", 0),
            (*b"minf", 0),
            (*b"mdia", 0),
            (*b"trak", 0),
            (*b"moov", 0),
        ] {
            data = boxed(kind, pad, &data);
        }
        file.extend(data);
        let mut read = |offset: u64, bytes: &mut [u8]| {
            bytes.copy_from_slice(&file[offset as usize..offset as usize + bytes.len()]);
            Ok(())
        };
        assert_eq!(
            mp4_config(&mut read, file.len() as u64, [*b"avc1", *b"avc3"], *b"avcC").unwrap(),
            config
        );
    }
}
