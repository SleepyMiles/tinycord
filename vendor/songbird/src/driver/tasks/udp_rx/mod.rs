mod decode_sizes;
mod playout_buffer;
mod ssrc_state;

use self::{decode_sizes::*, playout_buffer::*, ssrc_state::*};

use super::message::*;
use crate::driver::{CryptoMode, DecodeMode};
use crate::{
    constants::*,
    driver::crypto::Cipher,
    events::{context_data::VoiceTick, internal_data::*, CoreContext},
    Config,
};
use bytes::BytesMut;
use discortp::{
    demux::{self, DemuxedMut},
    rtp::RtpPacket,
};
use discortp::{MutablePacket, Packet};
use flume::Receiver;
use std::sync::{
    atomic::{AtomicU16, Ordering},
    RwLock,
};
use std::{
    collections::{HashMap, HashSet},
    num::Wrapping,
    sync::Arc,
    time::Duration,
};
use tokio::{net::UdpSocket, select, time::Instant};
use tracing::{debug, error, instrument, trace, warn};

type RtpSequence = Wrapping<u16>;
type RtpTimestamp = Wrapping<u32>;
type RtpSsrc = u32;

struct UdpRx {
    cipher: Cipher,
    crypto_mode: CryptoMode,
    decoder_map: HashMap<RtpSsrc, SsrcState>,
    config: Config,
    rx: Receiver<UdpRxMessage>,
    ssrc_signalling: Arc<SsrcTracker>,
    udp_socket: UdpSocket,
    dave_session: Arc<RwLock<Option<davey::DaveSession>>>,
    dave_protocol_version: Arc<AtomicU16>,
    /// tinycord patch: nonce counter for the RTCP keyframe requests we send.
    pli_counter: u32,
}

impl UdpRx {
    #[instrument(skip(self))]
    async fn run(&mut self, interconnect: &mut Interconnect) {
        let mut cleanup_time = Instant::now();
        let mut playout_time = Instant::now() + TIMESTEP_LENGTH;
        let mut byte_dest: Option<BytesMut> = None;

        loop {
            if byte_dest.is_none() {
                byte_dest = Some(BytesMut::zeroed(VOICE_PACKET_MAX));
            }

            select! {
                Ok((len, _addr)) = self.udp_socket.recv_from(byte_dest.as_mut().unwrap()) => {
                    let mut pkt = byte_dest.take().unwrap();
                    pkt.truncate(len);

                    self.process_udp_message(interconnect, pkt).await;
                },
                msg = self.rx.recv_async() => {
                    match msg {
                        Ok(UdpRxMessage::ReplaceInterconnect(i)) => {
                            *interconnect = i;
                        },
                        Ok(UdpRxMessage::SetConfig(new_config)) => {
                            if let DecodeMode::Decode(old_config) = &mut self.config.decode_mode {
                                if *old_config != new_config {
                                    *old_config = new_config;
                                    self.decoder_map.values_mut().for_each(|v| v.reconfigure_decoder(new_config));
                                }
                            }
                        },
                        Err(flume::RecvError::Disconnected) => break,
                    }
                },
                () = tokio::time::sleep_until(playout_time) => {
                    let mut tick = VoiceTick {
                        speaking: HashMap::new(),
                        silent: HashSet::new(),
                    };

                    for (ssrc, state) in &mut self.decoder_map {
                        match state.get_voice_tick(&self.config) {
                            Ok(Some(data)) => {
                                tick.speaking.insert(*ssrc, data);
                            },
                            Ok(None) => {
                                if !state.disconnected {
                                    tick.silent.insert(*ssrc);
                                }
                            },
                            Err(e) => {
                                warn!("Decode error for SSRC {ssrc}: {e:?}");
                                tick.silent.insert(*ssrc);
                            },
                        }
                    }

                    playout_time += TIMESTEP_LENGTH;

                    drop(interconnect.events.send(EventMessage::FireCoreEvent(CoreContext::VoiceTick(tick))));
                },
                () = tokio::time::sleep_until(cleanup_time) => {
                    // periodic cleanup.
                    let now = Instant::now();

                    // check ssrc map to see if the WS task has informed us of any disconnects.
                    loop {
                        // This is structured in an odd way to prevent deadlocks.
                        // while-let seemed to keep the dashmap iter() alive for block scope, rather than
                        // just the initialiser.
                        let id = {
                            if let Some(id) = self.ssrc_signalling.disconnected_users.iter().next().map(|v| *v.key()) {
                                id
                            } else {
                                break;
                            }
                        };

                        _ = self.ssrc_signalling.disconnected_users.remove(&id);
                        if let Some((_, ssrc)) = self.ssrc_signalling.user_ssrc_map.remove(&id) {
                            let _ = self.ssrc_signalling.ssrc_user_map.remove(&ssrc);

                            if let Some(state) = self.decoder_map.get_mut(&ssrc) {
                                // don't cleanup immediately: leave for later cycle
                                // this is key with reorder/jitter buffers where we may
                                // still need to decode post disconnect for ~0.2s.
                                state.prune_time = now + Duration::from_secs(1);
                                state.disconnected = true;
                            }
                        }
                    }

                    // now remove all dead ssrcs.
                    self.decoder_map.retain(|_, v| v.prune_time > now);

                    cleanup_time = now + Duration::from_secs(5);
                },
            }
        }
    }

    /// tinycord patch: transport-decrypt a video packet and pass it on, then
    /// send a keyframe request if one was asked for.
    fn handle_video(
        &mut self,
        rtp: &mut discortp::rtp::MutableRtpPacket<'_>,
        sink: crate::video_hook::VideoSink,
    ) {
        let raw = rtp.packet();
        if raw.len() < 12 {
            return;
        }
        let marker = raw[1] & 0x80 != 0;
        let payload_type = raw[1] & 0x7f;
        let seq = u16::from_be_bytes([raw[2], raw[3]]);
        let timestamp = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let ssrc = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        match self.cipher.decrypt_rtp_in_place(rtp) {
            Ok((start, tail)) => {
                let payload = rtp.payload();
                let len = payload.len();
                let tail = if rtp.get_padding() != 0 && len > tail {
                    tail + payload[len - tail - 1] as usize
                } else {
                    tail
                };
                if start + tail <= len {
                    let body = &payload[start..len - tail];
                    let pkt = crate::video_hook::VideoRtp {
                        ssrc,
                        seq,
                        timestamp,
                        marker,
                        payload_type,
                        body,
                    };
                    sink(&pkt, &self.dave_session);
                }
            },
            Err(e) => warn!("video RTP decryption failed: {:?}", e),
        }

        let media = crate::video_hook::PLI_REQUEST.swap(0, Ordering::Relaxed);
        if media != 0 {
            let sender = crate::video_hook::SELF_SSRC.load(Ordering::Relaxed);
            // RTCP payload-specific feedback, FMT 1 = PLI, length 2 words.
            let mut pli = vec![0x81, 206, 0x00, 0x02];
            pli.extend_from_slice(&sender.to_be_bytes());
            pli.extend_from_slice(&media.to_be_bytes());
            self.pli_counter = self.pli_counter.wrapping_add(1);
            match self.cipher.encrypt_raw(&mut pli, 8, self.pli_counter) {
                Ok(()) => {
                    if let Err(e) = self.udp_socket.try_send(&pli) {
                        warn!("keyframe request send failed: {e}");
                    }
                },
                Err(e) => warn!("keyframe request encrypt failed: {e:?}"),
            }
        }

        // tinycord patch: other RTCP the viewer asked to send (lost-packet
        // requests). The first 8 bytes stay in the clear.
        let out = std::mem::take(
            &mut *crate::video_hook::RTCP_OUT.lock().unwrap_or_else(|e| e.into_inner()),
        );
        for mut pkt in out {
            if pkt.len() < 8 {
                continue;
            }
            self.pli_counter = self.pli_counter.wrapping_add(1);
            match self.cipher.encrypt_raw(&mut pkt, 8, self.pli_counter) {
                Ok(()) => {
                    if let Err(e) = self.udp_socket.try_send(&pkt) {
                        debug!("RTCP send failed: {e}");
                    }
                },
                Err(e) => debug!("RTCP encrypt failed: {e:?}"),
            }
        }
    }

    async fn process_udp_message(&mut self, interconnect: &Interconnect, mut packet: BytesMut) {
        // NOTE: errors here (and in general for UDP) are not fatal to the connection.
        // Panics should be avoided due to adversarial nature of rx'd packets,
        // but correct handling should not prompt a reconnect.
        //
        // For simplicity, if the event task fails then we nominate the mixing thread
        // to rebuild their context etc. (hence, the `let _ =` statements.), as it will
        // try to make contact every 20ms.
        let crypto_mode = self.crypto_mode;

        // tinycord patch: on our own stream's connection, viewers' feedback
        // (keyframe requests, lost-packet reports) goes to tinycord.
        if self.config.video_send && packet.len() >= 8 && (200..=207).contains(&packet[1]) {
            let sink = crate::video_hook::RTCP_SINK.read().ok().and_then(|g| *g);
            if let Some(sink) = sink {
                if let Some(plain) = self.cipher.decrypt_raw(&packet, 8) {
                    sink(&plain);
                }
            }
            return;
        }

        // tinycord patch: Discord's "_rtpsize" modes keep exactly 8 bytes of
        // RTCP in the clear (header + sender SSRC). Upstream's path takes the
        // clear part from discortp's parse, which doesn't match, so every
        // voice RTCP packet failed to decrypt and spammed the log. Use the
        // same 8-byte scheme as the stream connection above.
        if packet.len() >= 8 && (200..=207).contains(&packet[1]) {
            let mut start = crypto_mode.payload_prefix_len();
            let mut tail = crypto_mode.payload_suffix_len();
            if self.config.decode_mode.should_decrypt() {
                match self.cipher.decrypt_raw(&packet, 8) {
                    Some(plain) => {
                        let plain_len = plain.len();
                        packet[..plain_len].copy_from_slice(&plain);
                        start = 8;
                        tail = packet.len() - plain_len;
                    },
                    None => debug!("RTCP decryption failed"),
                }
            }
            drop(interconnect.events.send(EventMessage::FireCoreEvent(
                CoreContext::RtcpPacket(InternalRtcpPacket {
                    packet: packet.freeze(),
                    payload_offset: start,
                    payload_end_pad: tail,
                }),
            )));
            return;
        }

        match demux::demux_mut(packet.as_mut()) {
            DemuxedMut::Rtp(mut rtp) => {
                // tinycord patch: video packets go to the video sink.
                if rtp.get_version() == RTP_VERSION && rtp.get_payload_type() != RTP_PROFILE_TYPE {
                    let sink = crate::video_hook::VIDEO_SINK.read().ok().and_then(|g| *g);
                    if let Some(sink) = sink {
                        self.handle_video(&mut rtp, sink);
                        return;
                    }
                }

                if !rtp_valid(&rtp.to_immutable()) {
                    error!("Illegal RTP message received.");
                    return;
                }

                let mut packet_data = if self.config.decode_mode.should_decrypt() {
                    let out = self.cipher.decrypt_rtp_in_place(&mut rtp).map(|(s, t)| {
                        if rtp.get_padding() != 0 {
                            let payload = rtp.payload();
                            let payload_length = payload.len();
                            let padding_count = payload[payload_length - t - 1] as usize;

                            (s, t + padding_count, true)
                        } else {
                            (s, t, true)
                        }
                    });

                    if let Err(ref e) = out {
                        warn!("RTP decryption failed: {:?}", e);
                    }

                    out.ok()
                } else {
                    None
                };

                if let Some((rtp_body_start, rtp_body_tail, decrypted)) = packet_data {
                    let ssrc = rtp.get_ssrc();
                    let payload = rtp.payload_mut();
                    let payload_length = payload.len();
                    let body = &mut payload[rtp_body_start..payload_length - rtp_body_tail];
                    let body_length = body.len();

                    // If the packet is transport-decrypted, DAVE is enabled, and the packet
                    // looks encrypted: https://daveprotocol.com/#protocol-frame-check
                    // The packet must be at least 11 bytes consisting of:
                    // - 8 byte truncated AES128-GCM authentication tag
                    // - 1 byte protocol supplemental data size
                    // - 2 byte magic marker
                    if decrypted
                        && body_length >= 11
                        && body[body_length - DAVE_MAGIC_MARKER.len()..body_length]
                            == DAVE_MAGIC_MARKER
                    {
                        // tinycord patch: an end-to-end encrypted frame while we
                        // think DAVE is off (e.g. mid-transition). Drop it, and Opus
                        // conceals the gap; upstream decoded the ciphertext as Opus,
                        // which is a burst of loud noise.
                        if self.dave_protocol_version.load(Ordering::Relaxed) == 0 {
                            return;
                        }

                        // Silently drop encrypted packets if it's not possible to decrypt them for
                        // one reason or another; otherwise there'd be error logs for trying to decode
                        // Opus
                        let Some(user_id) = self.ssrc_signalling.ssrc_user_map.get(&ssrc) else {
                            return;
                        };
                        let Some(ref mut dave_session) = *self.dave_session.write().unwrap() else {
                            return;
                        };

                        if !dave_session.is_ready() {
                            return;
                        }

                        let result = dave_session.decrypt(user_id.0, davey::MediaType::AUDIO, body);

                        match result {
                            Ok(decrypted_body) => {
                                packet_data = Some((
                                    rtp_body_start,
                                    rtp_body_tail + (body.len() - decrypted_body.len()),
                                    decrypted,
                                ));
                                body[..decrypted_body.len()].copy_from_slice(&decrypted_body);
                            },
                            Err(davey::errors::DecryptError::NoDecryptorForUser)
                            | Err(davey::errors::DecryptError::DecryptionFailed(
                                davey::errors::DecryptorDecryptError::NoValidCryptorFound {
                                    ..
                                },
                            )) => {
                                // Silently drop encrypted packets for users whose ratchets are not configured yet.
                                return;
                            },
                            Err(e) => {
                                error!(error = ?e, "DAVE decryption failed");
                                return;
                            },
                        }
                    }
                }

                let rtp = rtp.to_immutable();
                let (rtp_body_start, rtp_body_tail, decrypted) = packet_data.unwrap_or_else(|| {
                    (
                        crypto_mode.payload_prefix_len(),
                        crypto_mode.payload_suffix_len(),
                        false,
                    )
                });

                let entry = self
                    .decoder_map
                    .entry(rtp.get_ssrc())
                    .or_insert_with(|| SsrcState::new(&rtp, crypto_mode, &self.config));

                // Only do this on RTP, rather than RTCP -- this pins decoder state liveness
                // to *speech* rather than just presence.
                entry.refresh_timer(self.config.decode_state_timeout.into());

                let store_pkt = StoredPacket {
                    packet: packet.freeze(),
                    decrypted,
                    payload_end_pad: rtp_body_tail,
                };
                let packet = store_pkt.packet.clone();
                entry.store_packet(store_pkt, &self.config);

                drop(interconnect.events.send(EventMessage::FireCoreEvent(
                    CoreContext::RtpPacket(InternalRtpPacket {
                        packet,
                        payload_offset: rtp_body_start,
                        payload_end_pad: rtp_body_tail,
                    }),
                )));
            },
            DemuxedMut::Rtcp(mut rtcp) => {
                let packet_data = if self.config.decode_mode.should_decrypt() {
                    let out = self.cipher.decrypt_rtcp_in_place(&mut rtcp);

                    if let Err(ref e) = out {
                        warn!("RTCP decryption failed: {:?}", e);
                    }

                    out.ok()
                } else {
                    None
                };

                let (start, tail) = packet_data.unwrap_or_else(|| {
                    (
                        crypto_mode.payload_prefix_len(),
                        crypto_mode.payload_suffix_len(),
                    )
                });

                drop(interconnect.events.send(EventMessage::FireCoreEvent(
                    CoreContext::RtcpPacket(InternalRtcpPacket {
                        packet: packet.freeze(),
                        payload_offset: start,
                        payload_end_pad: tail,
                    }),
                )));
            },
            DemuxedMut::FailedParse(t) => {
                warn!("Failed to parse message of type {:?}.", t);
            },
            DemuxedMut::TooSmall => {
                warn!("Illegal UDP packet from voice server.");
            },
        }
    }
}

#[instrument(skip(interconnect, rx, cipher))]
pub(crate) async fn runner(
    mut interconnect: Interconnect,
    rx: Receiver<UdpRxMessage>,
    cipher: Cipher,
    crypto_mode: CryptoMode,
    config: Config,
    udp_socket: UdpSocket,
    ssrc_signalling: Arc<SsrcTracker>,
    dave_session: Arc<RwLock<Option<davey::DaveSession>>>,
    dave_protocol_version: Arc<AtomicU16>,
) {
    trace!("UDP receive handle started.");

    let mut state = UdpRx {
        cipher,
        crypto_mode,
        decoder_map: HashMap::new(),
        config,
        rx,
        ssrc_signalling,
        udp_socket,
        dave_session,
        dave_protocol_version,
        pli_counter: rand::random(),
    };

    state.run(&mut interconnect).await;

    trace!("UDP receive handle stopped.");
}

#[inline]
fn rtp_valid(packet: &RtpPacket<'_>) -> bool {
    packet.get_version() == RTP_VERSION && packet.get_payload_type() == RTP_PROFILE_TYPE
}
