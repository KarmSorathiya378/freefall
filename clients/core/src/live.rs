//! Drive Freefall's realtime protocol with a platform microphone.

use std::time::{Duration, Instant};

use crate::backend::Backends;
use crate::disclosure;
use crate::protocol::BrainEvent;
use crate::runner::{Args, RunHooks, connect_session, report_status};
use crate::session::Client;
use crate::transport::Transport;

const START_TIMEOUT: Duration = Duration::from_secs(20);
const AUDIO_POLL: Duration = Duration::from_millis(10);
// Keep a recent local frame available for the brain. The realtime backend
// still gates outgoing images on content, speech, and its own rate limit.
const SCREEN_INTERVAL: Duration = Duration::from_millis(250);
const POST_ACTION_INTERVAL: Duration = Duration::from_millis(50);

pub enum LiveOutput {
    Line(String),
    TranscriptPreview(Option<String>),
}

/// Start a Live session. The microphone factory runs only after explicit
/// consent, an initial frame, and the realtime provider's ready event.
pub fn run<A>(
    client_name: &str,
    args: &Args,
    backends: Backends,
    mut hooks: RunHooks,
    microphone: impl FnOnce() -> Result<A, String>,
    next_prompt: impl FnMut() -> Option<String>,
    mut output: impl FnMut(LiveOutput),
) -> Result<(), String>
where
    A: FnMut() -> Result<Option<Vec<u8>>, String>,
{
    let gate = hooks
        .consent
        .take()
        .ok_or("Live voice requires microphone and screen-sharing consent")?;
    let mut line = |text| output(LiveOutput::Line(text));
    let (mut client, created) = connect_session(client_name, args, backends, hooks, true, &mut line)?;
    let live = created
        .live_provider
        .as_deref()
        .filter(|provider| !provider.trim().is_empty())
        .ok_or(
            "The connected brain did not report a Live provider. Update the Freefall brain and configure Live voice.",
        )?;
    let grounder = created
        .grounder
        .as_deref()
        .ok_or("The connected brain cannot disclose its Live grounding provider. Update the Freefall brain.")?;
    let recipients = [
        Some(live),
        created.provider.as_deref(),
        created.decider.as_deref(),
        Some(grounder),
    ];
    let mut names: Vec<_> = recipients
        .into_iter()
        .filter_map(|spec| match spec {
            Some(spec) => disclosure::recipient(spec, &disclosure::env_base_url),
            None => Some("an unknown service".into()),
        })
        .chain(disclosure::brain_recipient(&args.brain))
        .collect();
    names.sort_unstable();
    names.dedup();
    gate.live().check(&names, &mut line)?;

    run_session(&mut client, microphone, next_prompt, &mut output)?;
    output(LiveOutput::Line("Live voice ended.".into()));
    Ok(())
}

fn capture<T: Transport>(client: &mut Client<T>) -> Result<(), String> {
    if client.capture_once()? {
        Ok(())
    } else {
        Err("Live voice stopped because the shared screen or app is unavailable.".into())
    }
}

fn run_session<T: Transport, A: FnMut() -> Result<Option<Vec<u8>>, String>>(
    client: &mut Client<T>,
    microphone: impl FnOnce() -> Result<A, String>,
    mut next_prompt: impl FnMut() -> Option<String>,
    mut output: impl FnMut(LiveOutput),
) -> Result<(), String> {
    client.poll_user()?;
    if client.stopped() {
        return Ok(());
    }
    let start = Instant::now();
    // Begin connecting to the provider while Windows captures the first frame.
    client.start_live()?;
    capture(client)?;
    let ready = loop {
        client.poll_user()?;
        if client.stopped() {
            return Ok(());
        }
        let remaining = START_TIMEOUT.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err("The Live provider did not connect within 20 seconds.".into());
        }
        match client.pump(remaining.min(AUDIO_POLL))? {
            Some(BrainEvent::LiveState(state)) if state.on => break state,
            Some(BrainEvent::LiveState(state)) => {
                return Err(state.error.unwrap_or_else(|| "Live voice was refused.".into()));
            }
            Some(BrainEvent::Error(event)) => return Err(event.message),
            _ => {}
        }
    };
    if ready.audio_rate != Some(24_000) {
        return Err("The Live provider did not accept 24 kHz microphone audio.".into());
    }
    // Refresh the view after connection setup in case the app changed.
    client.poll_user()?;
    if client.stopped() {
        return Ok(());
    }
    capture(client)?;
    let mut microphone = microphone()?;
    output(LiveOutput::Line(format!(
        "Listening ({:.0} ms to connect and start capture). Select Stop to end Live voice.",
        start.elapsed().as_secs_f64() * 1000.0
    )));

    let mut next_frame = Instant::now() + SCREEN_INTERVAL;
    let mut last_label = None;
    loop {
        client.poll_user()?;
        if client.stopped() {
            return Ok(());
        }
        // Text uses the brain's normal typed planner on this same session.
        // Some realtime audio models cannot accept a text turn directly.
        if let Some(text) = next_prompt() {
            client.send_text(&text)?;
        }
        // A bounded burst lets the capture device catch up after an image
        // read without delaying an incoming stop or action.
        for _ in 0..4 {
            let Some(pcm) = microphone()? else { break };
            client.send_audio(&pcm)?;
        }
        let event = client.pump(AUDIO_POLL.min(next_frame.saturating_duration_since(Instant::now())))?;
        if client.stopped() {
            return Ok(());
        }
        match event {
            Some(BrainEvent::LiveState(state)) if !state.on => return state.error.map_or(Ok(()), Err),
            Some(BrainEvent::LiveTranscript(turn)) => {
                let speaker = if turn.role == "user" { "You" } else { "Freefall" };
                let text = format!("{speaker}: {}", turn.text);
                if turn.complete {
                    output(LiveOutput::TranscriptPreview(None));
                    output(LiveOutput::Line(text));
                } else if !turn.text.trim().is_empty() {
                    output(LiveOutput::TranscriptPreview(Some(text)));
                }
            }
            Some(BrainEvent::LiveInterrupted) => output(LiveOutput::TranscriptPreview(None)),
            Some(BrainEvent::Say(reply)) => output(LiveOutput::Line(format!("Freefall: {}", reply.text))),
            Some(BrainEvent::Label(label)) => {
                report_status(label, &mut last_label, &mut |text| output(LiveOutput::Line(text)));
            }
            Some(BrainEvent::Error(error)) => output(LiveOutput::Line(error.message)),
            _ => {}
        }
        if client.take_screen_update() {
            // Let the app paint after a command before taking its next frame.
            next_frame = next_frame.min(Instant::now() + POST_ACTION_INTERVAL);
        }
        client.results.clear();
        if Instant::now() >= next_frame {
            capture(client)?;
            next_frame = Instant::now() + SCREEN_INTERVAL;
        }
        client.log.clear();
        client.said.clear();
        client.labels.clear();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::fakes;
    use crate::media::{MediaKind, decode};
    use crate::protocol::{encode, ev};
    use crate::session::ClientConfig;
    use crate::transport::{Incoming, MemTransport, mem_pair};

    fn session() -> (Client<MemTransport>, MemTransport) {
        let (transport, mut brain) = mem_pair();
        let created = json!({"session": "s_1", "brain": "test"});
        brain
            .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
            .unwrap();
        let mut client = Client::new(ClientConfig::new("test"), transport, fakes::backends(None).0);
        client.start(Duration::from_secs(1)).unwrap();
        (client, brain)
    }

    #[test]
    fn realtime_session_sends_mic_audio_without_a_text_prompt_or_audio_end() {
        let (mut client, mut brain) = session();
        let ready = json!({"on": true, "audio_rate": 24000});
        brain
            .send_text(encode(ev::LIVE_STATE, Some("s_1"), 0.0, 2, &ready))
            .unwrap();
        let mut opened = false;
        let mut sent = false;
        let (mut lines, mut previews) = (Vec::new(), Vec::new());
        run_session(
            &mut client,
            || {
                opened = true;
                Ok(|| {
                    if std::mem::replace(&mut sent, true) {
                        return Ok(None);
                    }
                    let reply = json!({"role": "agent", "text": "Heard you", "final": true});
                    let stopped = json!({"on": false});
                    let partial = json!({"role": "agent", "text": "Heard"});
                    let interrupted = json!({"interrupted": true});
                    for (i, (event, data)) in [
                        (ev::LIVE_TRANSCRIPT, &partial),
                        (ev::LIVE_ACTIVITY, &interrupted),
                        (ev::LIVE_TRANSCRIPT, &reply),
                        (ev::LIVE_STATE, &stopped),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        brain
                            .send_text(encode(event, Some("s_1"), 0.0, 3 + i as u64, data))
                            .unwrap();
                    }
                    Ok(Some(vec![1, 0, 2, 0]))
                })
            },
            || None,
            |update| match update {
                LiveOutput::Line(line) => lines.push(line),
                LiveOutput::TranscriptPreview(preview) => previews.push(preview),
            },
        )
        .unwrap();

        assert!(opened && sent);
        assert!(lines.iter().any(|line| line == "Freefall: Heard you"));
        assert_eq!(previews, [Some("Freefall: Heard".into()), None, None]);
        let mut events = Vec::new();
        let mut audio = Vec::new();
        while let Some(message) = brain.recv(Duration::ZERO).unwrap() {
            match message {
                Incoming::Text(text) => {
                    let envelope: Value = serde_json::from_str(&text).unwrap();
                    events.push(envelope["type"].as_str().unwrap().to_owned());
                }
                Incoming::Binary(packet) => {
                    let (kind, _, seq, payload) = decode(&packet).unwrap();
                    if kind == MediaKind::AudioIn {
                        audio.push((seq, payload.to_vec()));
                    }
                }
                Incoming::Closed => break,
            }
        }
        assert_eq!(&events[..2], &[ev::SESSION_CREATE, ev::LIVE_START]);
        assert!(
            !events
                .iter()
                .any(|e| e == ev::INPUT_TEXT_APPEND || e == ev::INPUT_AUDIO_END)
        );
        assert_eq!(audio, vec![(1, vec![1, 0, 2, 0])]);
    }

    #[test]
    fn a_refused_live_connection_never_opens_the_mic() {
        let (mut client, mut brain) = session();
        let refused = json!({"on": false, "error": "missing model key"});
        brain
            .send_text(encode(ev::LIVE_STATE, Some("s_1"), 0.0, 2, &refused))
            .unwrap();
        let mut opened = false;
        let result = run_session(
            &mut client,
            || {
                opened = true;
                Ok(|| Ok(None))
            },
            || None,
            |_| {},
        );
        assert!(!opened, "the microphone opened without a ready provider");
        assert_eq!(result, Err("missing model key".into()));
    }

    #[test]
    fn a_typed_follow_up_uses_the_current_session_with_no_audio() {
        let (mut client, mut brain) = session();
        brain
            .send_text(encode(
                ev::LIVE_STATE,
                Some("s_1"),
                0.0,
                2,
                &json!({"on": true, "audio_rate": 24000}),
            ))
            .unwrap();
        let mut text = Some("use a smaller font".to_string());
        run_session(
            &mut client,
            || Ok(|| Ok(None)),
            || {
                let follow_up = text.take();
                brain
                    .send_text(encode(ev::LIVE_STATE, Some("s_1"), 0.0, 3, &json!({"on": false})))
                    .unwrap();
                follow_up
            },
            |_| {},
        )
        .unwrap();
        let mut sent = Vec::new();
        while let Some(message) = brain.recv(Duration::ZERO).unwrap() {
            match message {
                Incoming::Text(raw) => {
                    let event: Value = serde_json::from_str(&raw).unwrap();
                    if event["type"] == ev::INPUT_TEXT_APPEND {
                        sent.push(event);
                    }
                }
                Incoming::Binary(packet) => assert_ne!(decode(&packet).unwrap().0, MediaKind::AudioIn),
                Incoming::Closed => break,
            }
        }
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["session"], "s_1");
        assert_eq!(sent[0]["data"]["text"], "use a smaller font");
    }
}
