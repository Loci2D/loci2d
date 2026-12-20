use super::packets::{ClientIntent, GamePacket};
use prost::Message;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Instant;

/// Inbound client intent paired with its originating UDP `GamePacket.sequence_id`,
/// `timestamp`, `room_id`, `session_epoch`, `ack_snapshot_tick`, `request_keyframe`,
/// `received_at`, and sender address for authoritative routing, epoch isolation,
/// RTT hold instrumentation, and response correlation (Issue #15, ADR-0022).
#[derive(Debug, Clone)]
pub struct InboundClientPacket {
    pub addr: SocketAddr,
    pub sequence_id: u64,
    pub timestamp: u64,
    pub room_id: u64,
    pub session_epoch: u32,
    pub ack_snapshot_tick: u64,
    pub request_keyframe: bool,
    pub received_at: Instant,
    pub intent: ClientIntent,
}

pub fn run_server(socket: Arc<UdpSocket>, intent_tx: mpsc::Sender<InboundClientPacket>) {
    let mut buf = [0u8; 2048];

    loop {
        // Receive data from any client
        match socket.recv_from(&mut buf) {
            Ok((num_bytes, src_addr)) => {
                let received_at = Instant::now();
                let received_data = &buf[..num_bytes];

                // Deserialize Protobuf GamePacket
                match GamePacket::decode(received_data) {
                    Ok(packet) => {
                        if let Some(intent) = packet.intent {
                            let _ = intent_tx.send(InboundClientPacket {
                                addr: src_addr,
                                sequence_id: packet.sequence_id,
                                timestamp: packet.timestamp,
                                room_id: packet.room_id,
                                session_epoch: packet.session_epoch,
                                ack_snapshot_tick: packet.ack_snapshot_tick,
                                request_keyframe: packet.request_keyframe,
                                received_at,
                                intent,
                            });
                        }
                    }
                    Err(e) => {
                        crate::log_warn!(
                            "Network",
                            "Failed to deserialize GamePacket from {}: {}",
                            src_addr,
                            e
                        );
                    }
                }
            }
            Err(e) => {
                crate::log_error!("Network", "Error receiving UDP data: {}", e);
            }
        }
    }
}
