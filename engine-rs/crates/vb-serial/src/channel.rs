// `SerialChannel` — the host-side serial-console channel model: one instance
// per VM serial console, wiring line discipline, bounded attach admission,
// redaction and typed events together.
//
// Direction of travel (mirrors the oracle bridge in `main.ts` /
// `worker-main.ts`):
//   - Guest → host: the adapter pushes bytes with [`SerialChannel::feed`];
//     the channel redacts, frames lines, and returns `SerialEvent`s. The
//     model never *pulls* from a transport — feeding is the injection seam.
//   - Host → guest: the adapter calls [`SerialChannel::send_input`] with an
//     injected [`ByteSink`] (mux attach stream, chardev); the channel
//     forwards without policy (admission lives at attach time, not per byte).
//
// Gating note: `Line` events are emitted regardless of attach state — a
// console *recorder* must see output even while nobody is attached (the
// TS reference records a serial logfile unconditionally, `qemu.ts`). Which
// consumers get which events (e.g. `Data` only to attached sessions) is the
// adapter's decision; this model just produces them.

use alloc::string::String;
use alloc::vec::Vec;

use crate::attach::{AttachConfig, AttachError, AttachId, AttachRegistry, AttachSessionInfo};
use crate::config::SerialChannelConfig;
use crate::events::{ByteSink, SerialEvent};
use crate::line::{LineDiscipline, LineOutcome};
use crate::redact::RedactionPolicy;

/// Host-side serial-console channel for one VM serial.
#[derive(Clone, Debug)]
pub struct SerialChannel {
    config: SerialChannelConfig,
    redaction: RedactionPolicy,
    discipline: LineDiscipline,
    registry: AttachRegistry,
    /// Redaction carry: bytes held back at a chunk boundary so a sensitive
    /// literal straddling chunks is still redacted (bounded by the policy).
    carry: Vec<u8>,
}

impl SerialChannel {
    /// Build a channel from a config. Fail-closed (RS-06): invalid bounds —
    /// zero widths, zero capacity, bad redaction markers/secrets — are
    /// rejected here rather than misbehaving later.
    pub fn new(config: SerialChannelConfig) -> Result<Self, String> {
        config.validate()?;
        let discipline = LineDiscipline::new(config.line.clone());
        let registry = AttachRegistry::new(AttachConfig {
            max_sessions: config.max_attach_sessions,
            max_name_len: config.max_attach_name_len,
        });
        let redaction = config.redaction.clone();
        Ok(Self {
            config,
            redaction,
            discipline,
            registry,
            carry: Vec::new(),
        })
    }

    /// The validated config in effect.
    pub fn config(&self) -> &SerialChannelConfig {
        &self.config
    }

    // ---- attach admission (worker-main.ts single-attach v1 oracle) ----

    /// Admit a named attach session; `Ok` carries the `Attached` event.
    /// Refusals: [`AttachError::CapacityExceeded`] (bounded sessions),
    /// [`AttachError::DuplicateName`], [`AttachError::InvalidName`].
    pub fn attach(&mut self, name: &str) -> Result<SerialEvent, AttachError> {
        let id = self.registry.try_attach(name)?;
        Ok(SerialEvent::Attached {
            id,
            name: String::from(name),
        })
    }

    /// Detach a session; `Ok` carries the `Detached` event, `None` when the
    /// id is unknown (already detached — idempotent from the caller's view).
    pub fn detach(&mut self, id: AttachId) -> Option<SerialEvent> {
        let info = self.registry.detach(id)?;
        Some(SerialEvent::Detached { id: info.id })
    }

    /// Live attach sessions (for adapters/observability).
    pub fn attach_sessions(&self) -> &[AttachSessionInfo] {
        self.registry.sessions()
    }

    /// Number of live attach sessions.
    pub fn attached_count(&self) -> usize {
        self.registry.len()
    }

    // ---- guest output (feed) ----

    /// Feed guest serial bytes. Redacts (streaming, carry-safe), frames
    /// lines, and returns the events this feed produced, in order:
    /// `Data` (the redacted chunk, if any bytes were safe to emit) followed
    /// by any `Line`/`LineOverflow` outcomes.
    pub fn feed(&mut self, guest_output: &[u8]) -> Vec<SerialEvent> {
        let mut events = Vec::new();
        let (out, new_carry) = self.redaction.redact_streaming(&self.carry, guest_output);
        self.carry = new_carry;
        if out.is_empty() {
            return events;
        }
        let outcomes = self.discipline.feed(&out);
        events.push(SerialEvent::Data(out));
        Self::push_line_outcomes(&mut events, outcomes);
        events
    }

    /// End of the guest serial stream (EOF): flush the redaction carry,
    /// flush any partial line, then emit the terminal `Eof` event — in that
    /// order, so consumers see every byte before the terminal event. Call
    /// once when the stream ends.
    pub fn finish(&mut self) -> Vec<SerialEvent> {
        let mut events = Vec::new();
        if !self.carry.is_empty() {
            let rest = self.redaction.redact_bytes(core::mem::take(&mut self.carry).as_slice());
            if !rest.is_empty() {
                let outcomes = self.discipline.feed(&rest);
                events.push(SerialEvent::Data(rest));
                Self::push_line_outcomes(&mut events, outcomes);
            }
        }
        Self::push_line_outcomes(&mut events, self.discipline.finish());
        events.push(SerialEvent::Eof);
        events
    }

    // ---- host input (send) ----

    /// Forward host console input (keypresses, pasted text) to the guest via
    /// the injected sink. No policy here: admission happened at attach time;
    /// this is the `main.ts` `stream.write` equivalent.
    pub fn send_input<S: ByteSink + ?Sized>(
        &mut self,
        sink: &mut S,
        host_input: &[u8],
    ) -> Result<(), String> {
        if host_input.is_empty() {
            return Ok(()); // nothing to write; not a transport error
        }
        sink.write_bytes(host_input)
    }

    fn push_line_outcomes(events: &mut Vec<SerialEvent>, outcomes: Vec<LineOutcome>) {
        for outcome in outcomes {
            match outcome {
                LineOutcome::Line { seq, bytes } => events.push(SerialEvent::Line { seq, bytes }),
                LineOutcome::Overflow { dropped_bytes } => {
                    events.push(SerialEvent::LineOverflow { dropped_bytes })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    /// Records everything written through it; the test seam for `ByteSink`.
    #[derive(Default)]
    struct Recorder {
        written: Vec<u8>,
        fail_with: Option<String>,
    }

    impl ByteSink for Recorder {
        fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
            match &self.fail_with {
                Some(err) => Err(err.clone()),
                None => {
                    self.written.extend_from_slice(bytes);
                    Ok(())
                }
            }
        }
    }

    fn channel() -> SerialChannel {
        SerialChannel::new(SerialChannelConfig::default()).expect("default config valid")
    }

    fn events_of(feed: &[SerialEvent]) -> Vec<&SerialEvent> {
        feed.iter().collect()
    }

    #[test]
    fn new_is_fail_closed_on_invalid_config() {
        let mut cfg = SerialChannelConfig::default();
        cfg.line.max_line_bytes = 0;
        assert!(SerialChannel::new(cfg).is_err());
        cfg = SerialChannelConfig::default();
        cfg.redaction = RedactionPolicy::new(vec![String::new()]);
        assert!(SerialChannel::new(cfg).is_err());
    }

    #[test]
    fn attach_emits_event_and_single_attach_v1_refuses_the_second() {
        let mut ch = channel();
        let ev = ch.attach("ui").expect("first attach");
        assert_eq!(
            ev,
            SerialEvent::Attached {
                id: ch.attach_sessions()[0].id,
                name: "ui".to_string()
            }
        );
        // Default capacity is 1 (worker-main.ts single-attach v1).
        let err = ch.attach("other").expect_err("second refused");
        assert!(matches!(err, AttachError::CapacityExceeded { limit: 1, .. }));
        assert_eq!(ch.attached_count(), 1);
    }

    #[test]
    fn detach_emits_event_and_frees_the_slot() {
        let mut ch = channel();
        let SerialEvent::Attached { id, .. } = ch.attach("ui").expect("attach") else {
            panic!("expected Attached")
        };
        assert_eq!(ch.detach(id), Some(SerialEvent::Detached { id }));
        assert_eq!(ch.detach(id), None); // idempotent
        assert!(ch.attach("ui2").is_ok());
    }

    #[test]
    fn feed_emits_data_then_line_events() {
        let mut ch = channel();
        let evs = ch.feed(b"login: root\n");
        assert_eq!(
            evs,
            vec![
                SerialEvent::Data(b"login: root\n".to_vec()),
                SerialEvent::Line { seq: 0, bytes: b"login: root".to_vec() },
            ]
        );
    }

    #[test]
    fn feed_redacts_secrets_in_data_and_line_output() {
        let mut ch = SerialChannel::new(SerialChannelConfig::with_secrets(vec![
            "s3cr3t".to_string(),
        ]))
        .expect("valid");
        // The secret straddles the chunk end, so it rides in the carry and is
        // redacted only when finish() flushes it.
        let mut data = Vec::new();
        for e in ch.feed(b"password=s3cr3t\n") {
            if let SerialEvent::Data(b) = e {
                data.extend_from_slice(&b);
            }
        }
        let evs = ch.finish();
        for e in &evs {
            if let SerialEvent::Data(b) = e {
                data.extend_from_slice(b);
            }
        }
        assert_eq!(data, b"password=[redacted]\n".to_vec());
        assert!(!data.windows(6).any(|w| w == b"s3cr3t"));
        assert!(evs
            .iter()
            .any(|e| matches!(e, SerialEvent::Line { seq: 0, .. })));
        assert_eq!(evs.last(), Some(&SerialEvent::Eof));
    }

    #[test]
    fn split_crlf_end_to_end() {
        let mut ch = channel();
        // Inactive redaction passes bytes through as Data; the trailing \r is
        // held by the line discipline until the next chunk disambiguates.
        assert_eq!(
            ch.feed(b"abc\r"),
            vec![SerialEvent::Data(b"abc\r".to_vec())]
        );
        let evs = ch.feed(b"\n");
        assert_eq!(
            evs,
            vec![
                SerialEvent::Data(b"\n".to_vec()),
                SerialEvent::Line { seq: 0, bytes: b"abc".to_vec() },
            ]
        );
    }

    #[test]
    fn overflow_event_is_observable() {
        let mut cfg = SerialChannelConfig::default();
        cfg.line.max_line_bytes = 4;
        let mut ch = SerialChannel::new(cfg).expect("valid");
        let evs = ch.feed(b"abcdef\n");
        assert_eq!(
            evs,
            vec![
                SerialEvent::Data(b"abcdef\n".to_vec()),
                SerialEvent::LineOverflow { dropped_bytes: 4 },
                SerialEvent::Line { seq: 0, bytes: b"ef".to_vec() },
            ]
        );
    }

    #[test]
    fn finish_flushes_partial_line_carry_and_eof_in_order() {
        let mut ch = channel();
        ch.feed(b"partial");
        let evs = ch.finish();
        assert_eq!(
            evs,
            vec![
                SerialEvent::Line { seq: 0, bytes: b"partial".to_vec() },
                SerialEvent::Eof,
            ]
        );
        // A second finish without new input only repeats the terminal event.
        assert_eq!(ch.finish(), vec![SerialEvent::Eof]);
    }

    #[test]
    fn finish_flushes_redaction_carry_before_eof() {
        let mut ch = SerialChannel::new(SerialChannelConfig::with_secrets(vec![
            "TOPSECRET".to_string(),
        ]))
        .expect("valid");
        // Chunk 1 ends mid-literal: the carry holds the "TOPSECR" prefix;
        // chunk 2 completes it, but the complete match still straddles the
        // holdback cut, so it is deferred until finish() flushes it.
        let mut data = Vec::new();
        for chunk in [b"leak TOPSECR".as_slice(), b"ET tail\n".as_slice()] {
            for e in ch.feed(chunk) {
                if let SerialEvent::Data(b) = e {
                    data.extend_from_slice(&b);
                }
            }
        }
        let evs = ch.finish();
        for e in &evs {
            if let SerialEvent::Data(b) = e {
                data.extend_from_slice(b);
            }
        }
        assert_eq!(data, b"leak [redacted] tail\n".to_vec());
        assert!(!data.windows(9).any(|w| w == b"TOPSECRET"));
        assert_eq!(evs.last(), Some(&SerialEvent::Eof));
    }

    #[test]
    fn send_input_forwards_to_the_injected_sink() {
        let mut ch = channel();
        let mut sink = Recorder::default();
        ch.send_input(&mut sink, b"reboot\n").expect("write ok");
        assert_eq!(sink.written, b"reboot\n".to_vec());
        // Empty input is a no-op, not an error.
        ch.send_input(&mut sink, b"").expect("empty ok");
        assert_eq!(sink.written, b"reboot\n".to_vec());
    }

    #[test]
    fn send_input_propagates_sink_errors() {
        let mut ch = channel();
        let mut sink = Recorder {
            written: Vec::new(),
            fail_with: Some("stream closed".to_string()),
        };
        let err = ch.send_input(&mut sink, b"x").expect_err("sink fails");
        assert_eq!(err, "stream closed");
    }

    #[test]
    fn line_events_continue_while_detached() {
        // Recorder semantics: log lines are produced regardless of attach
        // state (the TS reference logs the serial file unconditionally).
        let mut ch = channel();
        let id = match ch.attach("ui").expect("attach") {
            SerialEvent::Attached { id, .. } => id,
            _ => unreachable!(),
        };
        ch.detach(id);
        let evs = ch.feed(b"still logged\n");
        assert!(events_of(&evs).contains(&&SerialEvent::Line {
            seq: 0,
            bytes: b"still logged".to_vec()
        }));
    }
}