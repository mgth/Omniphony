//! Audio output controls: sample rate, output device selection and the
//! output-device list refresh.
//!
//! Each command forwards the one value edited to the renderer over OSC, never
//! the rest of the form: a value this model holds stale, or never received,
//! would be written over the renderer's.

use super::OscControlMsg;
use super::{SharedState, send_control};
use crate::osc_contract;

pub fn control_audio_sample_rate(state: &SharedState, sample_rate: i32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_AUDIO_SAMPLE_RATE.to_string(),
            value: sample_rate.max(0),
        },
    );
}

/// The output device; empty is the renderer's default.
pub fn set_output_device(state: &SharedState, device: String) {
    state.inner.lock().unwrap().app.audio.audio_output_device =
        (!device.trim().is_empty()).then(|| device.clone());
    control_audio_output_device(state, device);
}

/// The sample rate; 0 is "native".
pub fn set_sample_rate(state: &SharedState, rate: u32) {
    state.inner.lock().unwrap().app.audio.audio_sample_rate = (rate > 0).then_some(rate);
    control_audio_sample_rate(state, i32::try_from(rate).unwrap_or(i32::MAX));
}

/// The output file or named pipe. It is remembered even when empty — the
/// switch restores it — but only a path worth having is sent.
pub fn set_output_file(state: &SharedState, path: String) {
    state.inner.lock().unwrap().app.audio.audio_output_file = Some(path.clone());
    if !path.is_empty() {
        control_audio_output_file(state, path);
    }
}

pub fn control_audio_output_device(state: &SharedState, output_device: String) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_AUDIO_OUTPUT_DEVICE.to_string(),
            value: output_device.trim().to_string(),
        },
    );
}

pub fn control_audio_output_backend(state: &SharedState, backend: String) {
    state.inner.lock().unwrap().app.audio.audio_output_backend = Some(backend.clone());
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_AUDIO_OUTPUT_BACKEND.to_string(),
            value: backend.trim().to_string(),
        },
    );
}

pub fn control_audio_output_file(state: &SharedState, path: String) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_AUDIO_OUTPUT_FILE.to_string(),
            value: path.trim().to_string(),
        },
    );
}

pub fn control_audio_output_file_format(state: &SharedState, format: String) {
    state
        .inner
        .lock()
        .unwrap()
        .app
        .audio
        .audio_output_file_format = Some(format.clone());
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_AUDIO_OUTPUT_FILE_FORMAT.to_string(),
            value: format.trim().to_string(),
        },
    );
}

pub fn refresh_output_devices(state: &SharedState) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendNoArgs {
            address: osc_contract::CONTROL_AUDIO_OUTPUT_DEVICES_REFRESH.to_string(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::commands::tests::state_with_outbox;
    use crate::osc::Control;
    use crate::osc::apply::apply_audio_domain_state;

    fn sent(rx: &std::sync::mpsc::Receiver<Control>) -> Vec<(String, Vec<rosc::OscType>)> {
        rx.try_iter()
            .filter_map(|control| match control {
                Control::Send { address, args } => Some((address, args)),
                _ => None,
            })
            .collect()
    }

    /// An edit sends its own value and nothing else, whatever the model holds
    /// of the rest: a rate another client has cleared since, or settings the
    /// renderer never stated.
    #[test]
    fn an_edit_sends_its_own_value_alone() {
        let device = |value: &str| {
            (
                osc_contract::CONTROL_AUDIO_OUTPUT_DEVICE.to_owned(),
                vec![rosc::OscType::String(value.to_owned())],
            )
        };
        let rate = |value: i32| {
            (
                osc_contract::CONTROL_AUDIO_SAMPLE_RATE.to_owned(),
                vec![rosc::OscType::Int(value)],
            )
        };
        for stated in [
            "{}",
            r#"{"outputDevice": "dac", "sampleRate": 96000, "latencyTargetMs": 80}"#,
        ] {
            let (state, rx) = state_with_outbox(std::sync::Arc::new(|| {}));
            apply_audio_domain_state(&mut state.inner.lock().unwrap().app, stated);
            set_output_device(&state, "hw:1".into());
            assert_eq!(sent(&rx), [device("hw:1")], "{stated}");
            set_sample_rate(&state, 44100);
            assert_eq!(sent(&rx), [rate(44100)], "{stated}");
            // The default device and the native rate: what unsets each.
            set_output_device(&state, String::new());
            assert_eq!(sent(&rx), [device("")], "{stated}");
            set_sample_rate(&state, 0);
            assert_eq!(sent(&rx), [rate(0)], "{stated}");
            let live = state.read();
            assert_eq!(live.app.audio.audio_output_device, None);
            assert_eq!(live.app.audio.audio_sample_rate, None);
        }
    }
}
