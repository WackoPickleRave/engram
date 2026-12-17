use prost::Message;

use crate::proto;
use crate::{
    decode_entity_info, MSG_BINARY_SENSOR_STATE_RESPONSE, MSG_LIGHT_STATE_RESPONSE,
    MSG_LIST_ENTITIES_BINARY_SENSOR_RESPONSE, MSG_LIST_ENTITIES_LIGHT_RESPONSE,
    MSG_LIST_ENTITIES_MEDIA_PLAYER_RESPONSE, MSG_LIST_ENTITIES_NUMBER_RESPONSE,
    MSG_LIST_ENTITIES_SELECT_RESPONSE, MSG_LIST_ENTITIES_SENSOR_RESPONSE,
    MSG_LIST_ENTITIES_SWITCH_RESPONSE, MSG_MEDIA_PLAYER_STATE_RESPONSE, MSG_NUMBER_STATE_RESPONSE,
    MSG_SELECT_STATE_RESPONSE, MSG_SENSOR_STATE_RESPONSE, MSG_SWITCH_STATE_RESPONSE,
};

#[derive(Debug, Clone, PartialEq)]
pub enum EntityMetadata {
    Light {
        key: u32,
        object_id: String,
        name: String,
        effects: Vec<String>,
        supported_color_modes: Vec<i32>,
    },
    Number {
        key: u32,
        object_id: String,
        name: String,
        min_value: f32,
        max_value: f32,
        step: f32,
    },
    Select {
        key: u32,
        object_id: String,
        name: String,
        options: Vec<String>,
    },
    Sensor {
        key: u32,
        object_id: String,
        name: String,
        unit_of_measurement: String,
        device_class: String,
    },
    Switch {
        key: u32,
        object_id: String,
        name: String,
    },
    BinarySensor {
        key: u32,
        object_id: String,
        name: String,
        device_class: String,
    },
    MediaPlayer {
        key: u32,
        object_id: String,
        name: String,
    },
    Other {
        key: u32,
        object_id: String,
        name: String,
    },
}

impl EntityMetadata {
    pub fn key(&self) -> u32 {
        match self {
            Self::Light { key, .. }
            | Self::Number { key, .. }
            | Self::Select { key, .. }
            | Self::Sensor { key, .. }
            | Self::Switch { key, .. }
            | Self::BinarySensor { key, .. }
            | Self::MediaPlayer { key, .. }
            | Self::Other { key, .. } => *key,
        }
    }

    pub fn object_id(&self) -> &str {
        match self {
            Self::Light { object_id, .. }
            | Self::Number { object_id, .. }
            | Self::Select { object_id, .. }
            | Self::Sensor { object_id, .. }
            | Self::Switch { object_id, .. }
            | Self::BinarySensor { object_id, .. }
            | Self::MediaPlayer { object_id, .. }
            | Self::Other { object_id, .. } => object_id,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Light { name, .. }
            | Self::Number { name, .. }
            | Self::Select { name, .. }
            | Self::Sensor { name, .. }
            | Self::Switch { name, .. }
            | Self::BinarySensor { name, .. }
            | Self::MediaPlayer { name, .. }
            | Self::Other { name, .. } => name,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EntityState {
    LightState {
        key: u32,
        state: bool,
        brightness: f32,
        color_brightness: f32,
        red: f32,
        green: f32,
        blue: f32,
        effect: String,
    },
    NumberState {
        key: u32,
        state: f32,
        missing_state: bool,
    },
    SelectState {
        key: u32,
        state: String,
        missing_state: bool,
    },
    SensorState {
        key: u32,
        state: f32,
        missing_state: bool,
    },
    SwitchState {
        key: u32,
        state: bool,
    },
    BinarySensorState {
        key: u32,
        state: bool,
        missing_state: bool,
    },
    MediaPlayerState {
        key: u32,
        state: i32,
        volume: f32,
        muted: bool,
    },
}

impl EntityState {
    pub fn key(&self) -> u32 {
        match self {
            Self::LightState { key, .. }
            | Self::NumberState { key, .. }
            | Self::SelectState { key, .. }
            | Self::SensorState { key, .. }
            | Self::SwitchState { key, .. }
            | Self::BinarySensorState { key, .. }
            | Self::MediaPlayerState { key, .. } => *key,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LightCommandParams {
    pub key: u32,
    pub state: Option<bool>,
    pub brightness: Option<f32>,
    pub rgb: Option<[f32; 3]>,
    pub color_brightness: Option<f32>,
    pub effect: Option<String>,
}

pub fn build_light_command(params: &LightCommandParams) -> proto::LightCommandRequest {
    let mut cmd = proto::LightCommandRequest {
        key: params.key,
        ..Default::default()
    };
    if let Some(state) = params.state {
        cmd.has_state = true;
        cmd.state = state;
    }
    if let Some(brightness) = params.brightness {
        cmd.has_brightness = true;
        cmd.brightness = brightness;
    }
    if let Some([r, g, b]) = params.rgb {
        cmd.has_rgb = true;
        cmd.red = r;
        cmd.green = g;
        cmd.blue = b;
    }
    if let Some(color_brightness) = params.color_brightness {
        cmd.has_color_brightness = true;
        cmd.color_brightness = color_brightness;
    }
    if let Some(effect) = &params.effect {
        cmd.has_effect = true;
        cmd.effect = effect.clone();
    }
    cmd
}

pub fn build_number_command(key: u32, state: f32) -> proto::NumberCommandRequest {
    proto::NumberCommandRequest {
        key,
        state,
        ..Default::default()
    }
}

pub fn build_select_command(key: u32, state: impl Into<String>) -> proto::SelectCommandRequest {
    proto::SelectCommandRequest {
        key,
        state: state.into(),
        ..Default::default()
    }
}

pub fn build_switch_command(key: u32, state: bool) -> proto::SwitchCommandRequest {
    proto::SwitchCommandRequest {
        key,
        state,
        ..Default::default()
    }
}

#[allow(deprecated)]
pub fn decode_entity_metadata(msg_type: u32, payload: &[u8]) -> Option<EntityMetadata> {
    match msg_type {
        MSG_LIST_ENTITIES_LIGHT_RESPONSE => {
            proto::ListEntitiesLightResponse::decode(payload)
                .ok()
                .map(|m| EntityMetadata::Light {
                    key: m.key,
                    object_id: m.object_id,
                    name: m.name,
                    effects: m.effects,
                    supported_color_modes: m.supported_color_modes,
                })
        }
        MSG_LIST_ENTITIES_NUMBER_RESPONSE => proto::ListEntitiesNumberResponse::decode(payload)
            .ok()
            .map(|m| EntityMetadata::Number {
                key: m.key,
                object_id: m.object_id,
                name: m.name,
                min_value: m.min_value,
                max_value: m.max_value,
                step: m.step,
            }),
        MSG_LIST_ENTITIES_SELECT_RESPONSE => proto::ListEntitiesSelectResponse::decode(payload)
            .ok()
            .map(|m| EntityMetadata::Select {
                key: m.key,
                object_id: m.object_id,
                name: m.name,
                options: m.options,
            }),
        MSG_LIST_ENTITIES_SENSOR_RESPONSE => proto::ListEntitiesSensorResponse::decode(payload)
            .ok()
            .map(|m| EntityMetadata::Sensor {
                key: m.key,
                object_id: m.object_id,
                name: m.name,
                unit_of_measurement: m.unit_of_measurement,
                device_class: m.device_class,
            }),
        MSG_LIST_ENTITIES_SWITCH_RESPONSE => proto::ListEntitiesSwitchResponse::decode(payload)
            .ok()
            .map(|m| EntityMetadata::Switch {
                key: m.key,
                object_id: m.object_id,
                name: m.name,
            }),
        MSG_LIST_ENTITIES_BINARY_SENSOR_RESPONSE => {
            proto::ListEntitiesBinarySensorResponse::decode(payload)
                .ok()
                .map(|m| EntityMetadata::BinarySensor {
                    key: m.key,
                    object_id: m.object_id,
                    name: m.name,
                    device_class: m.device_class,
                })
        }
        MSG_LIST_ENTITIES_MEDIA_PLAYER_RESPONSE => {
            proto::ListEntitiesMediaPlayerResponse::decode(payload)
                .ok()
                .map(|m| EntityMetadata::MediaPlayer {
                    key: m.key,
                    object_id: m.object_id,
                    name: m.name,
                })
        }
        _ => decode_entity_info(msg_type, payload).map(|info| EntityMetadata::Other {
            key: info.key,
            object_id: String::new(),
            name: info.name,
        }),
    }
}

pub fn decode_typed_entity_state(msg_type: u32, payload: &[u8]) -> Option<EntityState> {
    match msg_type {
        MSG_LIGHT_STATE_RESPONSE => proto::LightStateResponse::decode(payload).ok().map(|m| {
            EntityState::LightState {
                key: m.key,
                state: m.state,
                brightness: m.brightness,
                color_brightness: m.color_brightness,
                red: m.red,
                green: m.green,
                blue: m.blue,
                effect: m.effect,
            }
        }),
        MSG_NUMBER_STATE_RESPONSE => proto::NumberStateResponse::decode(payload).ok().map(|m| {
            EntityState::NumberState {
                key: m.key,
                state: m.state,
                missing_state: m.missing_state,
            }
        }),
        MSG_SELECT_STATE_RESPONSE => proto::SelectStateResponse::decode(payload).ok().map(|m| {
            EntityState::SelectState {
                key: m.key,
                state: m.state,
                missing_state: m.missing_state,
            }
        }),
        MSG_SENSOR_STATE_RESPONSE => proto::SensorStateResponse::decode(payload).ok().map(|m| {
            EntityState::SensorState {
                key: m.key,
                state: m.state,
                missing_state: m.missing_state,
            }
        }),
        MSG_SWITCH_STATE_RESPONSE => proto::SwitchStateResponse::decode(payload).ok().map(|m| {
            EntityState::SwitchState {
                key: m.key,
                state: m.state,
            }
        }),
        MSG_BINARY_SENSOR_STATE_RESPONSE => proto::BinarySensorStateResponse::decode(payload)
            .ok()
            .map(|m| EntityState::BinarySensorState {
                key: m.key,
                state: m.state,
                missing_state: m.missing_state,
            }),
        MSG_MEDIA_PLAYER_STATE_RESPONSE => proto::MediaPlayerStateResponse::decode(payload)
            .ok()
            .map(|m| EntityState::MediaPlayerState {
                key: m.key,
                state: m.state,
                volume: m.volume,
                muted: m.muted,
            }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        MSG_LIST_ENTITIES_MEDIA_PLAYER_RESPONSE, MSG_LIST_ENTITIES_NUMBER_RESPONSE,
        MSG_LIST_ENTITIES_SELECT_RESPONSE, MSG_LIST_ENTITIES_SENSOR_RESPONSE,
        MSG_LIST_ENTITIES_SWITCH_RESPONSE,
    };

    #[test]
    #[allow(deprecated)]
    fn test_decode_list_entities_and_states() {
        let light_meta_pkt = proto::ListEntitiesLightResponse {
            object_id: "panel".into(),
            key: 10,
            name: "Panel".into(),
            effects: vec!["None".into(), "Plasma".into(), "Radar".into()],
            supported_color_modes: vec![35],
            ..Default::default()
        }
        .encode_to_vec();
        let meta = decode_entity_metadata(MSG_LIST_ENTITIES_LIGHT_RESPONSE, &light_meta_pkt).unwrap();
        assert_eq!(
            meta,
            EntityMetadata::Light {
                key: 10,
                object_id: "panel".into(),
                name: "Panel".into(),
                effects: vec!["None".into(), "Plasma".into(), "Radar".into()],
                supported_color_modes: vec![35],
            }
        );

        let num_pkt = proto::ListEntitiesNumberResponse {
            object_id: "led_speed".into(),
            key: 11,
            name: "LED Speed".into(),
            min_value: 0.25,
            max_value: 4.0,
            step: 0.05,
            ..Default::default()
        }
        .encode_to_vec();
        assert!(matches!(
            decode_entity_metadata(MSG_LIST_ENTITIES_NUMBER_RESPONSE, &num_pkt),
            Some(EntityMetadata::Number { key: 11, min_value, max_value, step, .. })
                if (min_value - 0.25).abs() < 1e-6 && (max_value - 4.0).abs() < 1e-6 && (step - 0.05).abs() < 1e-6
        ));

        let sel_pkt = proto::ListEntitiesSelectResponse {
            object_id: "music_visualization".into(),
            key: 12,
            name: "Music Visualization".into(),
            options: vec!["Off".into(), "All styles".into(), "Spectrum".into()],
            ..Default::default()
        }
        .encode_to_vec();
        assert!(matches!(
            decode_entity_metadata(MSG_LIST_ENTITIES_SELECT_RESPONSE, &sel_pkt),
            Some(EntityMetadata::Select { key: 12, options, .. }) if options.len() == 3
        ));

        let sen_pkt = proto::ListEntitiesSensorResponse {
            object_id: "illuminance".into(),
            key: 13,
            name: "Illuminance".into(),
            unit_of_measurement: "lx".into(),
            device_class: "illuminance".into(),
            ..Default::default()
        }
        .encode_to_vec();
        assert!(matches!(
            decode_entity_metadata(MSG_LIST_ENTITIES_SENSOR_RESPONSE, &sen_pkt),
            Some(EntityMetadata::Sensor { key: 13, .. })
        ));

        let sw_pkt = proto::ListEntitiesSwitchResponse {
            object_id: "voice_indication".into(),
            key: 14,
            name: "Voice Indication".into(),
            ..Default::default()
        }
        .encode_to_vec();
        assert!(matches!(
            decode_entity_metadata(MSG_LIST_ENTITIES_SWITCH_RESPONSE, &sw_pkt),
            Some(EntityMetadata::Switch { key: 14, .. })
        ));

        let bs_pkt = proto::ListEntitiesBinarySensorResponse {
            object_id: "hardware_mic_mute".into(),
            key: 15,
            name: "Hardware Mic Mute".into(),
            device_class: "".into(),
            ..Default::default()
        }
        .encode_to_vec();
        assert!(matches!(
            decode_entity_metadata(MSG_LIST_ENTITIES_BINARY_SENSOR_RESPONSE, &bs_pkt),
            Some(EntityMetadata::BinarySensor { key: 15, .. })
        ));

        let mp_pkt = proto::ListEntitiesMediaPlayerResponse {
            object_id: "media_player".into(),
            key: 16,
            name: "Media Player".into(),
            ..Default::default()
        }
        .encode_to_vec();
        assert!(matches!(
            decode_entity_metadata(MSG_LIST_ENTITIES_MEDIA_PLAYER_RESPONSE, &mp_pkt),
            Some(EntityMetadata::MediaPlayer { key: 16, .. })
        ));

        // States
        let light_st = proto::LightStateResponse {
            key: 10,
            state: true,
            brightness: 0.75,
            color_brightness: 1.0,
            red: 0.2,
            green: 0.4,
            blue: 0.9,
            effect: "Plasma".into(),
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(
            decode_typed_entity_state(MSG_LIGHT_STATE_RESPONSE, &light_st),
            Some(EntityState::LightState {
                key: 10,
                state: true,
                brightness: 0.75,
                color_brightness: 1.0,
                red: 0.2,
                green: 0.4,
                blue: 0.9,
                effect: "Plasma".into(),
            })
        );

        let num_st = proto::NumberStateResponse {
            key: 11,
            state: 1.5,
            missing_state: false,
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(
            decode_typed_entity_state(MSG_NUMBER_STATE_RESPONSE, &num_st),
            Some(EntityState::NumberState {
                key: 11,
                state: 1.5,
                missing_state: false,
            })
        );

        let sel_st = proto::SelectStateResponse {
            key: 12,
            state: "Spectrum".into(),
            missing_state: false,
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(
            decode_typed_entity_state(MSG_SELECT_STATE_RESPONSE, &sel_st),
            Some(EntityState::SelectState {
                key: 12,
                state: "Spectrum".into(),
                missing_state: false,
            })
        );

        let sen_st = proto::SensorStateResponse {
            key: 13,
            state: 1234.5,
            missing_state: false,
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(
            decode_typed_entity_state(MSG_SENSOR_STATE_RESPONSE, &sen_st),
            Some(EntityState::SensorState {
                key: 13,
                state: 1234.5,
                missing_state: false,
            })
        );

        let sw_st = proto::SwitchStateResponse {
            key: 14,
            state: false,
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(
            decode_typed_entity_state(MSG_SWITCH_STATE_RESPONSE, &sw_st),
            Some(EntityState::SwitchState {
                key: 14,
                state: false,
            })
        );

        let bs_st = proto::BinarySensorStateResponse {
            key: 15,
            state: true,
            missing_state: false,
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(
            decode_typed_entity_state(MSG_BINARY_SENSOR_STATE_RESPONSE, &bs_st),
            Some(EntityState::BinarySensorState {
                key: 15,
                state: true,
                missing_state: false,
            })
        );

        let mp_st = proto::MediaPlayerStateResponse {
            key: 16,
            state: 2,
            volume: 0.45,
            muted: false,
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(
            decode_typed_entity_state(MSG_MEDIA_PLAYER_STATE_RESPONSE, &mp_st),
            Some(EntityState::MediaPlayerState {
                key: 16,
                state: 2,
                volume: 0.45,
                muted: false,
            })
        );
    }

    #[test]
    fn test_encode_commands() {
        let light_cmd = build_light_command(&LightCommandParams {
            key: 10,
            state: Some(true),
            brightness: Some(0.8),
            rgb: Some([0.1, 0.5, 0.9]),
            color_brightness: Some(1.0),
            effect: Some("Radar".into()),
        });
        let decoded_light =
            proto::LightCommandRequest::decode(light_cmd.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded_light.key, 10);
        assert!(decoded_light.has_state && decoded_light.state);
        assert!(decoded_light.has_brightness && (decoded_light.brightness - 0.8).abs() < 1e-6);
        assert!(decoded_light.has_rgb && (decoded_light.blue - 0.9).abs() < 1e-6);
        assert!(decoded_light.has_color_brightness && (decoded_light.color_brightness - 1.0).abs() < 1e-6);
        assert!(decoded_light.has_effect && decoded_light.effect == "Radar");

        let num_cmd = build_number_command(11, 2.5);
        let decoded_num =
            proto::NumberCommandRequest::decode(num_cmd.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded_num.key, 11);
        assert!((decoded_num.state - 2.5).abs() < 1e-6);

        let sel_cmd = build_select_command(12, "Polar");
        let decoded_sel =
            proto::SelectCommandRequest::decode(sel_cmd.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded_sel.key, 12);
        assert_eq!(decoded_sel.state, "Polar");

        let sw_cmd = build_switch_command(14, false);
        let decoded_sw =
            proto::SwitchCommandRequest::decode(sw_cmd.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded_sw.key, 14);
        assert!(!decoded_sw.state);
    }
}
