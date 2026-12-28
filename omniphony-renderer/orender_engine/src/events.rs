#[derive(Debug, Clone, Default, PartialEq)]
pub struct Event {
    id: Option<u32>,
    sample_pos: Option<u64>,
    pos: Option<[f64; 3]>,
    gain_db: Option<i8>,
    /// Object spatial extent per axis (w, d, h), each in [0.0, 1.0].
    /// `None` indicates no size update in this event (preserve previous state).
    size: Option<[f64; 3]>,
    ramp_length: Option<u32>,
}

impl Event {
    pub fn with_id(id: u32) -> Self {
        Self {
            id: Some(id),
            ..Default::default()
        }
    }

    pub fn id(&self) -> Option<u32> {
        self.id
    }

    pub fn pos(&self) -> Option<&[f64]> {
        self.pos.as_ref().map(|p| p.as_slice())
    }

    pub fn gain_db(&self) -> Option<i8> {
        self.gain_db
    }

    pub fn size(&self) -> Option<[f64; 3]> {
        self.size
    }

    pub fn ramp_length(&self) -> Option<u32> {
        self.ramp_length
    }

    pub fn sample_pos(&self) -> Option<u64> {
        self.sample_pos
    }

    pub fn set_sample_pos(&mut self, pos: u64) {
        self.sample_pos = Some(pos);
    }

    pub fn set_pos(&mut self, pos: [f64; 3]) {
        self.pos = Some(pos);
    }

    pub fn set_gain_db(&mut self, gain: i8) {
        self.gain_db = Some(gain);
    }

    pub fn set_size(&mut self, size: [f64; 3]) {
        self.size = Some(size);
    }

    pub fn set_ramp_length(&mut self, len: u32) {
        self.ramp_length = Some(len);
    }
}

#[derive(Default)]
pub struct Configuration {
    pub events: Vec<Event>,
}

impl Configuration {
    pub fn new(events: Vec<Event>) -> Self {
        Self { events }
    }
}

// ---------------------------------------------------------------------------
// Conversions from ABI-stable bridge types
// ---------------------------------------------------------------------------

impl From<bridge_api::REvent> for Event {
    fn from(r: bridge_api::REvent) -> Self {
        let mut e = Event::with_id(r.id);
        e.set_sample_pos(r.sample_pos);
        e.set_gain_db(r.gain_db);
        e.set_ramp_length(r.ramp_duration);
        if r.has_pos {
            e.set_pos(r.pos);
            e.set_size(r.size);
        }
        e
    }
}

impl From<&bridge_api::RMetadataFrame> for Configuration {
    fn from(frame: &bridge_api::RMetadataFrame) -> Self {
        let mut conf = Self::default();
        conf.refill(frame);
        conf
    }
}

/// The events whose memory is kept from one payload to the next: more than the
/// objects of any presentation.
pub(crate) const KEPT_EVENTS: usize = 256;

impl Configuration {
    /// What `frame` states in place of what was here, in the same memory.
    pub fn refill(&mut self, frame: &bridge_api::RMetadataFrame) {
        let before = self.events.len();
        self.events.clear();
        // (One payload with any number of them does not leave their memory
        // behind for ever; a stream of long ones keeps it.)
        if before <= KEPT_EVENTS {
            self.events.shrink_to(KEPT_EVENTS);
        }
        self.events
            .extend(frame.events.iter().cloned().map(Event::from));
    }
}

#[cfg(test)]
mod refill_tests {
    use super::*;
    use abi_stable::std_types::RVec;

    fn payload(events: u32) -> bridge_api::RMetadataFrame {
        let event = |id| bridge_api::REvent {
            id,
            sample_pos: 0,
            has_pos: true,
            pos: [0.0; 3],
            gain_db: 0,
            size: [0.0; 3],
            ramp_duration: 0,
        };
        bridge_api::RMetadataFrame {
            events: (0..events).map(event).collect(),
            object_channels: RVec::new(),
            channel_gains: RVec::new(),
            name_updates: RVec::new(),
            sample_pos: 0,
            ramp_duration: 0,
        }
    }

    /// Payloads as long as the last are taken in without new memory, whatever
    /// their length; one long payload does not leave its own behind.
    #[test]
    fn the_memory_kept_is_what_the_stream_needs() {
        let mut configuration = Configuration::default();
        for events in [40, 1000] {
            configuration.refill(&payload(events));
            let memory = configuration.events.as_ptr();
            for _ in 0..3 {
                configuration.refill(&payload(events));
                assert_eq!(configuration.events.as_ptr(), memory);
            }
        }
        configuration.refill(&payload(40));
        configuration.refill(&payload(40));
        assert!(configuration.events.capacity() <= KEPT_EVENTS);
    }
}
