# Listening in Plexi

Status: active

Stint: 2246

## What a person controls

A person chooses where their next utterance goes before the microphone opens. The host owns the microphone, the on-screen indicator and local transcription. A subscription expresses interest in a transcript. Only a deliberate action in the Plexi window starts capture. Listening ships as a separate experiment, off by default. Enabling speech output never enables the microphone.

In the command palette, **Choose voice destination** lists eligible panes in the current context. Each entry shows the host-resolved name, pane and workspace. Select the Assistant conversation or a subscribed plugin. There is one destination at a time. Switching destinations stops capture and discards unfinished audio before the new destination can be armed.

| Mode | Start | Finish | Cancel |
|---|---|---|---|
| Push-to-talk | Hold the configured talk key with the destination visible. Ignore repeats. | Release to transcribe the captured utterance and deliver a final result. | Escape, a lost key-up, loss of focus or a capture limit discards the utterance. |
| Always-on | Choose **Start continuous listening** and confirm the named destination in a host prompt. | Local speech detection ends each utterance at silence. Remain armed for the next utterance while the destination is visible. | **Stop listening** or Escape disarms the session, closes the device and discards pending results. |

The first use also requires macOS microphone access. If access needs a system dialog, return to idle after the dialog and require a fresh start. A restored workspace, a CLI command, a synthetic key event or a plugin callback cannot arm capture. Continuous listening never resumes automatically after sleep, relaunch or a change of workspace.

## Make an open microphone unmistakable

Reserve a host-owned strip in the active window above pane content that survives zoom and overlays. Show a microphone glyph, a text state, the mode, the destination and a reachable **Stop listening** action. Announce changes to assistive technology. A static badge works with reduced motion. The first visible frame naming the destination must precede opening the stream. Keep the indicator visible through device shutdown. Distinguish an open mic awaiting speech from recording, local processing with the mic closed, and failure.

If the strip cannot stay visible, disarm. This includes hiding or minimizing the window, losing foreground focus or switching away from the target pane. Stop and revoke take precedence over a release or an arriving recognition result. An input failure closes the device and gives a specific recovery action. Never silently switch microphones.

## Capture and delivery

The host model owns the selected destination and a session generation. Bind that generation to the live context, pane instance, consumer and conversation or package identity. A host effect opens the device only after consent and indicator presentation. The audio callback writes to bounded memory. A worker does resampling, speech detection and recognition locally. Dispatch results through the host service loop, independent of frame rate. Discard overflow, silence, partial results and failed recognition with an explicit outcome. Release buffers promptly. Never spool samples, send audio to a provider or log words.

The host stops playback before accepting push-to-talk. During continuous listening, pause input and discard pending microphone frames while the host speaks. Indicate the pause and resume only within the same visible, authorized session. This prevents an Assistant reply from becoming another instruction.

## Consumers

- **Assistant** registers its visible conversation as a destination. For each final result, the host checks the bound conversation again and submits one ordinary desktop turn marked as spoken. Show the recognized text in the transcript. The existing [Assistant authority model](assistant-authority-model.md) governs provider use, tool prompts and cross-context access. A spoken answer to an approval question cannot approve anything. If the conversation is busy, show the undelivered text for manual review and keep it out of subsequent turns.
- **Plugins** declare a transcript capability and return a subscribe effect through the SDK. The [permissions broker](prm/permissions-broker.md) checks the requesting instance, package and scope at use. The host supplies an opaque subscription handle. A grant lets that instance appear in the chooser. It cannot select itself, open the device, subscribe to another context or receive raw samples. Unsubscribe and pane teardown invalidate the handle. A plugin receives a final event with its handle, an utterance identifier and text, or a content-free error or termination event. Any downstream network or tool use requires its own authority.

Check the session generation, live target, user selection, experiment and grants again immediately before delivery. Consume an utterance identifier at most once. Drop a stale result even if a new pane has reused the same name. A slow subscriber gets a bounded delivery queue and an explicit overrun that stops capture. Never reroute or replay speech to another subscriber. A revoked grant, device disconnect, subscriber crash or host shutdown cancels the worker, invalidates queued output and closes the stream. Log only lifecycle, destination kind and outcome. Normal transcript retention begins at successful delivery.

## Evidence

Drive a fake device and recognizer through press, repeat, release, cancellation, end-of-speech and playback interruption. Race final delivery against revocation, pane replacement, a context switch and stop. Assert the device is closed and late events disappear. Use a hostile plugin fixture to try selecting itself and claiming another instance's handle. Inspect the indicator in narrow, zoomed and reduced-motion scenes. On an installed Mac, verify the privacy prompt, indicator timing, hardware release and feedback suppression with a real microphone.
