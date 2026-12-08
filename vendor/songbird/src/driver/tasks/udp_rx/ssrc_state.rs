use super::*;
use crate::{
    driver::{
        tasks::error::{Error, Result},
        Channels,
        DecodeConfig,
        DecodeMode,
    },
    events::context_data::{RtpData, VoiceData},
};
use discortp::{rtp::RtpExtensionPacket, Packet, PacketSize};
use opus2::{Decoder as OpusDecoder, ErrorCode};
use tracing::{error, warn};

#[derive(Debug)]
pub struct SsrcState {
    playout_buffer: PlayoutBuffer,
    crypto_mode: CryptoMode,
    decoder: OpusDecoder,
    decode_size: PacketDecodeSize,
    pub(crate) prune_time: Instant,
    pub(crate) disconnected: bool,
    channels: Channels,
    /// tinycord patch: frames of concealment left to play if the buffer runs
    /// dry mid-speech (refilled each time a real packet plays).
    conceal_left: u8,
}

/// tinycord patch: how long to keep a voice going with Opus' concealment
/// when its packets run late (3 x 20 ms), instead of cutting it off.
const CONCEAL_FRAMES: u8 = 3;

impl SsrcState {
    pub fn new(pkt: &RtpPacket<'_>, crypto_mode: CryptoMode, config: &Config) -> Self {
        let playout_capacity = config.playout_buffer_length.get() + config.playout_spike_length;
        let (sample_rate, channels) = match config.decode_mode {
            DecodeMode::Decode(config) => (config.sample_rate, config.channels),
            DecodeMode::Decrypt | DecodeMode::Pass => Default::default(),
        };

        Self {
            playout_buffer: PlayoutBuffer::new(usize::from(playout_capacity), pkt.get_sequence().0),
            crypto_mode,
            decoder: OpusDecoder::new(sample_rate.into(), channels.into())
                .expect("Failed to create new Opus decoder for source."),
            decode_size: PacketDecodeSize::TwentyMillis,
            prune_time: Instant::now() + config.decode_state_timeout.into(),
            disconnected: false,
            channels,
            conceal_left: 0,
        }
    }

    pub fn reconfigure_decoder(&mut self, config: DecodeConfig) {
        self.decoder = OpusDecoder::new(config.sample_rate.into(), config.channels.into())
            .expect("Failed to create new Opus decoder for source.");

        self.channels = config.channels;
    }

    pub fn store_packet(&mut self, packet: StoredPacket, config: &Config) {
        self.playout_buffer.store_packet(packet, config);
    }

    pub fn refresh_timer(&mut self, state_timeout: Duration) {
        if !self.disconnected {
            self.prune_time = Instant::now() + state_timeout;
        }
    }

    pub fn get_voice_tick(&mut self, config: &Config) -> Result<Option<VoiceData>> {
        // Acquire a packet from the playout buffer:
        // Update nexts, lasts...
        // different cases: null packet who we want to decode as a miss, and packet who we must ignore temporarily.
        let should_decode = config.decode_mode.should_decode();
        let m_pkt = self.playout_buffer.fetch_packet(config);
        let pkt = match m_pkt {
            PacketLookup::Packet(p) => Some(p),
            PacketLookup::MissedPacket => None,
            PacketLookup::Filling => {
                // tinycord patch: the buffer ran dry mid-speech (packets
                // running late). Like Discord's jitter buffer, keep the voice
                // going with Opus' concealment for a few frames (it fades out
                // by itself) instead of cutting it off, which clicks.
                if should_decode && self.conceal_left > 0 {
                    self.conceal_left -= 1;
                    let audio = self.conceal(None)?;
                    return Ok(Some(VoiceData {
                        packet: None,
                        decoded_voice: Some(audio),
                    }));
                }
                return Ok(None);
            },
        };

        let mut out = VoiceData {
            packet: None,
            decoded_voice: None,
        };

        if let Some(StoredPacket {
            packet,
            decrypted,
            payload_end_pad,
        }) = pkt
        {
            let rtp = RtpPacket::new(&packet).unwrap();
            let extensions = rtp.get_extension() != 0;

            let payload = rtp.payload();
            let payload_offset = self.crypto_mode.payload_prefix_len();
            // tinycord patch: stop where the Opus data stops. Upstream only
            // took off the transport tag/nonce, so RTP padding and the whole
            // DAVE trailer (auth tag, nonce, magic) went into Opus as part of
            // the frame: the voice's highs decoded as noise, and frames in
            // SILK (speech-only) mode decoded a fake "redundant" frame from
            // those bytes, which is a full-scale pop.
            let Some(payload_end) = payload
                .len()
                .checked_sub(payload_end_pad)
                .filter(|end| *end >= payload_offset)
            else {
                return Err(Error::IllegalVoicePacket);
            };

            // We still need to compute missed packets here in case of long loss chains or similar.
            // This occurs due to the fallback in 'store_packet' (i.e., empty buffer and massive seq difference).
            // Normal losses should be handled by the below `else` branch.
            let new_seq: u16 = rtp.get_sequence().into();
            let missed_packets = new_seq.saturating_sub(self.playout_buffer.next_seq().0);

            // TODO: maybe hand over audio and extension indices alongside packet?
            let decoded = self.scan_and_decode(
                &payload[payload_offset..payload_end],
                extensions,
                missed_packets,
                should_decode && decrypted,
            );
            let audio = match decoded {
                Ok((audio, _packet_size)) => audio,
                // tinycord patch: a frame Opus can't decode is concealed
                // rather than cut out of the voice.
                Err(e) if should_decode => {
                    warn!("Concealing a frame that failed to decode: {e:?}");
                    Some(self.conceal(None)?)
                },
                Err(e) => return Err(e),
            };
            if audio.is_some() {
                self.conceal_left = CONCEAL_FRAMES;
            }

            let rtp_data = RtpData {
                packet,
                payload_offset,
                payload_end_pad,
            };

            out.packet = Some(rtp_data);
            out.decoded_voice = audio;
        } else if should_decode {
            // tinycord patch: a lost packet. If the one after it is already
            // here, rebuild the lost frame from the copy Opus keeps inside it
            // (in-band FEC, which Discord sends); otherwise conceal it.
            let next = self.playout_buffer.peek_next().and_then(|p| {
                if p.decrypted {
                    opus_range(&p.packet, self.crypto_mode, p.payload_end_pad)
                        .map(|(s, e)| p.packet.slice(s..e))
                } else {
                    None
                }
            });
            out.decoded_voice = Some(self.conceal(next.as_deref())?);
        }

        Ok(Some(out))
    }

    /// tinycord patch: exactly one 20 ms frame for a packet we don't have:
    /// rebuilt from the next packet's FEC data when given, else Opus' packet
    /// loss concealment. (Upstream asked for a buffer twice that size, which
    /// made Opus conceal 40 ms per lost 20 ms.)
    fn conceal(&mut self, next: Option<&[u8]>) -> Result<Vec<i16>> {
        let channels = self.channels.channels();
        let mut audio = vec![0i16; channels * MONO_FRAME_SIZE];
        let len = match next {
            Some(next) => match self.decoder.decode(next, &mut audio, true) {
                Ok(len) => len,
                Err(_) => self.decoder.decode(&[], &mut audio, false)?,
            },
            None => self.decoder.decode(&[], &mut audio, false)?,
        };
        audio.truncate(channels * len);
        Ok(audio)
    }

    fn scan_and_decode(
        &mut self,
        data: &[u8],
        extension: bool,
        missed_packets: u16,
        decode: bool,
    ) -> Result<(Option<Vec<i16>>, usize)> {
        let start = if extension {
            RtpExtensionPacket::new(data)
                .map(|pkt| pkt.packet_size())
                .ok_or_else(|| {
                    error!("Extension packet indicated, but insufficient space.");
                    Error::IllegalVoicePacket
                })
        } else {
            Ok(0)
        }?;

        let pkt = if decode {
            let mut out = vec![0; self.decode_size.len()];

            for _ in 0..missed_packets {
                let dest_samples = (&mut out[..])
                    .try_into()
                    .expect("Decode logic will cap decode buffer size at i32::MAX.");
                if let Err(e) = self.decoder.decode(&[], dest_samples, false) {
                    warn!("Issue while decoding for missed packet: {:?}.", e);
                }
            }

            // In general, we should expect 20 ms frames.
            // However, Discord occasionally like to surprise us with something bigger.
            // This is *sender-dependent behaviour*.
            //
            // This should scan up to find the "correct" size that a source is using,
            // and then remember that.
            loop {
                let tried_audio_len = self.decoder.decode(&data[start..], &mut out, false);
                match tried_audio_len {
                    Ok(audio_len) => {
                        // Decoding to stereo: audio_len refers to sample count irrespective of channel count.
                        // => multiply by number of channels.
                        out.truncate(self.channels.channels() * audio_len);

                        break;
                    },
                    Err(e) if e.code() == ErrorCode::BufferTooSmall => {
                        if self.decode_size.can_bump_up() {
                            self.decode_size = self.decode_size.bump_up();
                            out = vec![0; self.decode_size.len()];
                        } else {
                            error!("Received packet larger than Opus standard maximum,");
                            return Err(Error::IllegalVoicePacket);
                        }
                    },
                    Err(e) => {
                        error!("Failed to decode received packet: {:?}.", e);
                        return Err(e.into());
                    },
                }
            }

            Some(out)
        } else {
            None
        };

        Ok((pkt, data.len() - start))
    }
}

/// tinycord patch: where the Opus data sits inside a stored RTP packet
/// (after the header and any header extension, before `payload_end_pad`).
fn opus_range(packet: &[u8], crypto_mode: CryptoMode, payload_end_pad: usize) -> Option<(usize, usize)> {
    let rtp = RtpPacket::new(packet)?;
    let payload = rtp.payload();
    let header_len = packet.len() - payload.len();
    let mut start = crypto_mode.payload_prefix_len();
    let end = payload.len().checked_sub(payload_end_pad)?;
    if rtp.get_extension() != 0 {
        start += RtpExtensionPacket::new(payload.get(start..end)?)?.packet_size();
    }
    (start < end).then_some((header_len + start, header_len + end))
}

#[cfg(test)]
mod tinycord_tests {
    use super::*;
    use crate::driver::{Channels, DecodeConfig, DecodeMode, SampleRate};
    use bytes::Bytes;
    use opus2::{Application, Bitrate, Channels as OpusChannels, Decoder, Encoder};
    use std::num::NonZeroU8;

    const DAVE_TRAILER: [u8; 13] = [1, 2, 3, 4, 5, 6, 7, 8, 0x81, 0x01, 13, 0xFA, 0xFA];

    fn config() -> Config {
        Config::default()
            .decode_mode(DecodeMode::Decode(DecodeConfig::new(Channels::Mono, SampleRate::Hz48000)))
            .playout_buffer_length(NonZeroU8::new(3).unwrap())
            .playout_spike_length(2)
    }

    /// Voiced, speech-like 20 ms frames.
    fn frames(n: usize) -> Vec<Vec<i16>> {
        (0..n)
            .map(|f| {
                (0..960)
                    .map(|i| {
                        let t = (f * 960 + i) as f32 / 48_000.0;
                        let f0 = 120.0 + 30.0 * (6.0 * t).sin();
                        let s: f32 = (1..20)
                            .map(|k| (2.0 * std::f32::consts::PI * f0 * k as f32 * t).sin() / k as f32)
                            .sum();
                        (s * 6_000.0) as i16
                    })
                    .collect()
            })
            .collect()
    }

    /// Opus packets the way a friend's client might send them: speech-only
    /// (SILK) at a low bitrate, with in-band FEC.
    fn encode(pcm: &[Vec<i16>]) -> Vec<Vec<u8>> {
        let mut enc = Encoder::new(48_000, OpusChannels::Mono, Application::Voip).unwrap();
        enc.set_bitrate(Bitrate::Bits(20_000)).unwrap();
        enc.set_inband_fec(true).unwrap();
        enc.set_packet_loss_perc(20).unwrap();
        pcm.iter().map(|f| enc.encode_vec(f, 4000).unwrap()).collect()
    }

    /// An RTP packet as it sits after transport decryption: header with the
    /// extension bit, a header extension, the (DAVE-decrypted) Opus frame,
    /// the DAVE trailer, then the 20 bytes of transport tag + nonce.
    fn packet(seq: u16, opus: &[u8]) -> StoredPacket {
        let mut p = vec![0x90, 0x78];
        p.extend_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(&(seq as u32 * 960).to_be_bytes());
        p.extend_from_slice(&1234u32.to_be_bytes());
        p.extend_from_slice(&[0xBE, 0xDE, 0x00, 0x01, 0x10, 0xAA, 0x00, 0x00]);
        p.extend_from_slice(opus);
        p.extend_from_slice(&DAVE_TRAILER);
        p.extend_from_slice(&[0u8; 20]);
        StoredPacket { packet: Bytes::from(p), decrypted: true, payload_end_pad: 20 + DAVE_TRAILER.len() }
    }

    fn state(first: &StoredPacket, cfg: &Config) -> SsrcState {
        SsrcState::new(&RtpPacket::new(&first.packet).unwrap(), CryptoMode::Aes256Gcm, cfg)
    }

    fn reference(pkts: &[Vec<u8>]) -> Vec<Vec<i16>> {
        let mut dec = Decoder::new(48_000, OpusChannels::Mono).unwrap();
        pkts.iter()
            .map(|p| {
                let mut out = vec![0i16; 960];
                let n = dec.decode(p, &mut out, false).unwrap();
                out.truncate(n);
                out
            })
            .collect()
    }

    /// The DAVE trailer must not reach Opus: what plays is exactly what a
    /// clean decode of the frames gives.
    #[test]
    fn dave_trailer_is_not_decoded() {
        let cfg = config();
        let pkts = encode(&frames(40));
        assert!(pkts.iter().all(|p| p[0] >> 3 <= 11), "expected SILK-only frames");
        let want = reference(&pkts);
        let stored: Vec<StoredPacket> = pkts.iter().enumerate().map(|(i, p)| packet(i as u16, p)).collect();
        let mut st = state(&stored[0], &cfg);
        for p in stored {
            st.store_packet(p, &cfg);
        }
        for (i, want) in want.iter().enumerate() {
            let got = st.get_voice_tick(&cfg).unwrap().expect("a frame").decoded_voice.expect("audio");
            assert_eq!(&got, want, "frame {i} differs from a clean decode");
        }
    }

    /// A lost packet is rebuilt from the next packet's FEC copy (one 20 ms
    /// frame, close to the original), not just guessed.
    #[test]
    fn lost_packet_uses_fec() {
        let cfg = config();
        let pcm = frames(30);
        let pkts = encode(&pcm);
        let lost = 15;
        let mut st = state(&packet(0, &pkts[0]), &cfg);
        for (i, p) in pkts.iter().enumerate() {
            if i != lost {
                st.store_packet(packet(i as u16, p), &cfg);
            }
        }
        let mut out = Vec::new();
        for _ in 0..pkts.len() {
            let v = st.get_voice_tick(&cfg).unwrap().expect("a frame").decoded_voice.expect("audio");
            assert_eq!(v.len(), 960, "every tick is exactly 20 ms");
            out.push(v);
        }
        // Plain concealment of the same loss, for comparison.
        let mut plc = Decoder::new(48_000, OpusChannels::Mono).unwrap();
        let mut guess = vec![0i16; 960];
        for p in &pkts[..lost] {
            plc.decode(p, &mut guess, false).unwrap();
        }
        plc.decode(&[], &mut guess, false).unwrap();
        let clean = &reference(&pkts)[lost];
        let err = |a: &[i16]| a.iter().zip(clean).map(|(x, y)| ((*x as f64) - (*y as f64)).powi(2)).sum::<f64>();
        let (fec_err, plc_err) = (err(&out[lost]), err(&guess));
        println!("lost frame error: FEC {fec_err:.3e}, concealment only {plc_err:.3e}");
        assert!(fec_err < plc_err * 0.5, "FEC should beat concealment");
    }

    /// Running dry mid-speech plays a few frames of concealment, then stops.
    #[test]
    fn running_dry_fades_instead_of_cutting() {
        let cfg = config();
        let pkts = encode(&frames(10));
        let mut st = state(&packet(0, &pkts[0]), &cfg);
        for (i, p) in pkts.iter().enumerate() {
            st.store_packet(packet(i as u16, p), &cfg);
        }
        for _ in 0..pkts.len() {
            assert!(st.get_voice_tick(&cfg).unwrap().unwrap().decoded_voice.is_some());
        }
        for k in 0..CONCEAL_FRAMES {
            let v = st.get_voice_tick(&cfg).unwrap().expect("concealment").decoded_voice.unwrap();
            assert_eq!(v.len(), 960, "concealment frame {k}");
        }
        assert!(st.get_voice_tick(&cfg).unwrap().is_none(), "then silence");
    }
}
