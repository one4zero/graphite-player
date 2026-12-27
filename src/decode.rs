//! Декодирование: Symphonia (и libopus для Opus), а для HE-AAC и прочего незнакомого — Media Foundation.
//! Наружу всегда выдаётся стерео f32 с частотой исходного файла.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Once, OnceLock};

use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::units::{Time, TimeBase};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, HSTRING};

pub struct Source {
    kind: Kind,
    pub rate: u32,
    pub duration: Option<f64>,
    /// Готовые к выводу стереосэмплы.
    pub pending: Vec<f32>,
    /// После перемотки: всё, что раньше этой секунды, отбрасывается.
    skip_to: Option<f64>,
    path: PathBuf,
    ended: bool,
}

enum Kind {
    Sym(Sym),
    Mf(IMFSourceReader, usize),
}

struct Sym {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track: u32,
    time_base: Option<TimeBase>,
    buf: Vec<f32>,
}

// IMFSourceReader свободно передаётся между потоками MTA, а все наши рабочие потоки — MTA.
unsafe impl Send for Source {}

type Res<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

impl Source {
    /// Открывает файл и сразу декодирует первый кусок, чтобы звук можно было запустить без ожидания.
    pub fn open(path: &Path) -> Res<Source> {
        // Недоступный файл нет смысла пробовать вторым декодером.
        File::open(path).map_err(|_| "Файл не найден или занят".to_string())?;
        Self::open_sym(path).or_else(|_| Self::open_mf(path)).map_err(|_| "Не удалось прочитать файл".to_string())
    }

    fn open_sym(path: &Path) -> Res<Source> {
        let (format, track, time_base, duration) = probe(path)?;
        let params = format
            .tracks()
            .iter()
            .find(|t| t.id == track)
            .and_then(|t| t.codec_params.as_ref())
            .and_then(|p| p.audio())
            .ok_or("нет звуковой дорожки")?;
        // AAC с ядром до 24 кГц — почти всегда HE-AAC: Symphonia сыграла бы его без верхних частот.
        if params.codec == CODEC_ID_AAC && params.sample_rate.is_some_and(|r| r <= 24_000) {
            return Err("HE-AAC".into());
        }
        let decoder = codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())
            .map_err(err)?;
        let mut s = Source {
            kind: Kind::Sym(Sym { format, decoder, track, time_base, buf: Vec::new() }),
            rate: 0,
            duration,
            pending: Vec::new(),
            skip_to: None,
            path: path.to_path_buf(),
            ended: false,
        };
        while s.pending.is_empty() {
            if !s.decode_more()? {
                break;
            }
        }
        if s.rate == 0 { Err("пустой файл".into()) } else { Ok(s) }
    }

    fn open_mf(path: &Path) -> Res<Source> {
        unsafe {
            mf_start();
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), None).map_err(err)?;
            let all = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
            let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
            reader.SetStreamSelection(all, false).map_err(err)?;
            reader.SetStreamSelection(audio, true).map_err(err)?;
            let ty = MFCreateMediaType().map_err(err)?;
            ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(err)?;
            ty.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float).map_err(err)?;
            reader.SetCurrentMediaType(audio, None, &ty).map_err(err)?;
            let ty = reader.GetCurrentMediaType(audio).map_err(err)?;
            let rate = ty.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).map_err(err)?;
            let channels = ty.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).map_err(err)? as usize;
            let duration = mf_duration(&reader);
            let mut s = Source {
                kind: Kind::Mf(reader, channels),
                rate,
                duration,
                pending: Vec::new(),
                skip_to: None,
                path: path.to_path_buf(),
                ended: false,
            };
            while s.pending.is_empty() {
                if !s.decode_more()? {
                    break;
                }
            }
            Ok(s)
        }
    }

    /// Дописывает в `pending` следующий кусок. `false` — файл закончился.
    pub fn decode_more(&mut self) -> Res<bool> {
        let more = self.decode_packet();
        self.ended |= !matches!(more, Ok(true));
        more
    }

    fn decode_packet(&mut self) -> Res<bool> {
        let start = self.pending.len();
        let time = match &mut self.kind {
            Kind::Sym(s) => loop {
                let packet = match s.format.next_packet() {
                    Ok(Some(p)) => p,
                    Ok(None) | Err(SymError::ResetRequired) => return Ok(false),
                    // Обрезанный файл: доигрываем то, что было.
                    Err(_) if self.rate != 0 => return Ok(false),
                    Err(e) => return Err(err(e)),
                };
                if packet.track_id != s.track {
                    continue;
                }
                match s.decoder.decode(&packet) {
                    Ok(audio) => {
                        let channels = audio.spec().channels().count();
                        self.rate = audio.spec().rate();
                        s.buf.resize(audio.samples_interleaved(), 0.0);
                        audio.copy_to_slice_interleaved(&mut s.buf);
                        to_stereo(&s.buf, channels, &mut self.pending);
                        break s.time_base.and_then(|tb| tb.calc_time(packet.pts)).map(|t| t.as_secs_f64());
                    }
                    Err(SymError::DecodeError(_)) => continue,
                    Err(e) => return Err(err(e)),
                }
            },
            Kind::Mf(reader, channels) => unsafe {
                let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
                let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
                reader
                    .ReadSample(audio, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))
                    .map_err(err)?;
                if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                    // Настоящая частота AAC выясняется только на первом кадре.
                    let ty = reader.GetCurrentMediaType(audio).map_err(err)?;
                    self.rate = ty.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).map_err(err)?;
                    *channels = ty.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).map_err(err)? as usize;
                }
                if let Some(sample) = sample {
                    let buf = sample.ConvertToContiguousBuffer().map_err(err)?;
                    let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
                    buf.Lock(&mut data, None, Some(&mut len)).map_err(err)?;
                    if len >= 4 {
                        let pcm = std::slice::from_raw_parts(data as *const f32, len as usize / 4);
                        to_stereo(pcm, *channels, &mut self.pending);
                    }
                    let _ = buf.Unlock();
                } else if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    return Ok(false);
                }
                Some(ts as f64 / 1e7)
            },
        };
        if let Some(target) = self.skip_to {
            let frames = (self.pending.len() - start) / 2;
            let drop = ((target - time.unwrap_or(target)) * self.rate as f64).round().max(0.0) as usize;
            if drop < frames {
                self.skip_to = None;
            }
            self.pending.drain(start..start + drop.min(frames) * 2);
        }
        Ok(true)
    }

    pub fn seek(&mut self, secs: f64) -> Res<()> {
        // Дочитанный до конца MP4 Symphonia перемотать уже не может, поэтому файл открывается заново.
        if self.ended {
            *self = Source::open(&self.path)?;
        }
        match &mut self.kind {
            Kind::Sym(s) => {
                let time = Time::try_from_secs_f64(secs).ok_or("время вне диапазона")?;
                s.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(s.track) }).map_err(err)?;
                s.decoder.reset();
            }
            Kind::Mf(reader, _) => unsafe {
                reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from((secs * 1e7) as i64)).map_err(err)?;
            },
        }
        self.pending.clear();
        self.skip_to = Some(secs);
        Ok(())
    }
}

fn codecs() -> &'static CodecRegistry {
    static CODECS: OnceLock<CodecRegistry> = OnceLock::new();
    CODECS.get_or_init(|| {
        let mut registry = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        registry.register_audio_decoder::<symphonia_adapter_libopus::OpusDecoder>();
        registry
    })
}

type Probed = (Box<dyn FormatReader>, u32, Option<TimeBase>, Option<f64>);

fn probe(path: &Path) -> Res<Probed> {
    let file = File::open(path).map_err(err)?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let format = symphonia::default::get_probe()
        .probe(&hint, stream, Default::default(), Default::default())
        .map_err(err)?;
    let track = format.default_track(TrackType::Audio).ok_or("нет звуковой дорожки")?;
    let (id, tb) = (track.id, track.time_base);
    let rate = track.codec_params.as_ref().and_then(|p| p.audio()).and_then(|p| p.sample_rate);
    let duration = match (tb, track.duration) {
        (Some(tb), Some(d)) => tb.calc_duration(d).map(|t| t.as_secs_f64()),
        _ => track.num_frames.zip(rate).map(|(n, r)| n as f64 / r as f64),
    };
    Ok((format, id, tb, duration.filter(|d| *d > 0.0)))
}

/// Длительность без декодирования — для списка.
pub fn duration_of(path: &Path) -> Option<f64> {
    if let Ok((_, _, _, Some(d))) = probe(path) {
        return Some(d);
    }
    unsafe {
        mf_start();
        MFCreateSourceReaderFromURL(&HSTRING::from(path), None).ok().and_then(|r| mf_duration(&r))
    }
}

fn mf_start() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    });
}

unsafe fn mf_duration(reader: &IMFSourceReader) -> Option<f64> {
    let v = unsafe { reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION) }.ok()?;
    u64::try_from(&v).ok().map(|t| t as f64 / 1e7).filter(|d| *d > 0.0)
}

fn to_stereo(pcm: &[f32], channels: usize, out: &mut Vec<f32>) {
    match channels {
        0 => {}
        1 => out.extend(pcm.iter().flat_map(|s| [*s, *s])),
        2 => out.extend_from_slice(pcm),
        // L R C LFE Ls Rs …: центр и тылы подмешиваются в обе стороны.
        n => out.extend(pcm.chunks_exact(n).flat_map(|f| {
            let c = f[2] * 0.7;
            let at = |i: usize| f.get(i).copied().unwrap_or(0.0) * 0.5;
            [((f[0] + c + at(4)) * 0.6).clamp(-1.0, 1.0), ((f[1] + c + at(5)) * 0.6).clamp(-1.0, 1.0)]
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Файлы создаёт tests/make-fixtures.sh: синус 440 Гц первые 2 секунды, затем 1320 Гц до 4-й секунды.
    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
    }

    fn read_all(s: &mut Source) -> Vec<f32> {
        while s.decode_more().unwrap() {}
        std::mem::take(&mut s.pending)
    }

    /// Частота по числу переходов через ноль в левом канале.
    fn freq(pcm: &[f32], rate: u32) -> f64 {
        let left: Vec<f32> = pcm.iter().step_by(2).copied().collect();
        let crossings = left.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        crossings as f64 * rate as f64 / left.len() as f64
    }

    fn check(name: &str) {
        let _ = unsafe {
            windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED)
        };
        let path = fixture(name);
        let mut s = Source::open(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        let rate = s.rate as usize;
        assert!((s.duration.expect("длительность") - 4.0).abs() < 0.12, "{name}: длительность {:?}", s.duration);
        assert!((duration_of(&path).unwrap() - 4.0).abs() < 0.12, "{name}: длительность в списке");
        let pcm = read_all(&mut s);
        let secs = pcm.len() as f64 / 2.0 / rate as f64;
        assert!((secs - 4.0).abs() < 0.12, "{name}: декодировано {secs} с");
        let f = freq(&pcm[rate..rate * 3], s.rate);
        assert!((f - 440.0).abs() < 8.0, "{name}: частота в начале {f}");

        // Перемотка вперёд до 1,5 с: остаётся 2,5 с, из них 0,5 с низкого тона.
        s.seek(1.5).unwrap();
        let pcm = read_all(&mut s);
        let secs = pcm.len() as f64 / 2.0 / rate as f64;
        assert!((secs - 2.5).abs() < 0.12, "{name}: после перемотки осталось {secs} с");
        let low = freq(&pcm[rate / 5..rate * 4 / 5], s.rate);
        let high = freq(&pcm[rate * 3 / 2..rate * 3], s.rate);
        assert!((low - 440.0).abs() < 12.0 && (high - 1320.0).abs() < 20.0, "{name}: тоны {low} / {high}");

        // И назад, уже с конца файла.
        s.seek(0.0).unwrap();
        let secs = read_all(&mut s).len() as f64 / 2.0 / rate as f64;
        assert!((secs - 4.0).abs() < 0.12, "{name}: после возврата {secs} с");
    }

    #[test]
    fn mp3() { check("tone.mp3") }
    #[test]
    fn mp3_without_header() { check("tone-noxing.mp3") }
    #[test]
    fn mp3_vbr_mono() { check("tone-vbr.mp3") }
    #[test]
    fn wav_16() { check("tone.wav") }
    #[test]
    fn wav_24() { check("tone24.wav") }
    #[test]
    fn wav_float_96k() { check("tone-f32.wav") }
    #[test]
    fn flac() { check("tone.flac") }
    #[test]
    fn m4a_aac() { check("tone.m4a") }
    #[test]
    fn m4a_alac() { check("tone-alac.m4a") }
    #[test]
    fn m4a_low_rate() { check("tone-22k.m4a") }
    #[test]
    fn ogg_vorbis() { check("tone.ogg") }
    #[test]
    fn ogg_opus() { check("tone-opus.ogg") }
    #[test]
    fn surround() { check("tone-51.wav") }

    #[test]
    fn garbage_is_error() {
        assert!(Source::open(&fixture("garbage.mp3")).is_err());
        assert!(Source::open(&fixture("empty.wav")).is_err());
        assert!(Source::open(&fixture("нет такого.wav")).is_err());
    }
}
