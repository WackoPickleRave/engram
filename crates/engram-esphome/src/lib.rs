pub mod client;
pub mod entities;
pub mod error;
pub mod transport;

pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/_.rs"));
}

include!(concat!(env!("OUT_DIR"), "/wire_ids.rs"));

pub use client::{
    ConnectedDeviceInfo, EspHomeClient, EspHomeClientConfig, EspHomeEventHandler, NamedEntityState,
    VoiceStartRequest, VOICE_SUBSCRIBE_FLAG_API_AUDIO,
};
pub use entities::{
    build_light_command, build_number_command, build_select_command, build_switch_command,
    decode_entity_metadata, decode_typed_entity_state, EntityMetadata, EntityState,
    LightCommandParams,
};
pub use error::EspHomeError;
pub use transport::{accept_noise_transport, connect_transport, FrameReader, FrameWriter, RawPacket};
