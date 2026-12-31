# UFO status bridge

Sends this Harness's session lifecycle events to the **UFO** floating status light, so the light
turns green while a turn runs, yellow when the Harness is waiting for you, and goes out when the
session ends. UFO needs no configuration on this side: it reads the same event inbox that the other
agent CLIs write.

## What is reported

| Harness moment | UFO light |
| --- | --- |
| `turn/start` | green (the session's light appears) |
| your prompt is admitted (`user/message`, `source.kind = "user"`) | green, with the prompt text in the tooltip |
| the agent asks you a question (`user-questions/request`) | **yellow** — this includes the blocking `ask_user_question` calls that never reach a projection |
| the question is answered, dismissed, or times out | green |
| an approval is requested (`approval/asked`) | yellow, with the reason |
| the approval is decided (`approval/decided`) | green |
| `turn/end` with `reason.kind = "completed"` | green flash, then yellow |
| `turn/end` with `reason.kind = "interrupted"` | yellow (you interrupted; it is not a clean finish) |
| `session/disposed` | flash, then the light is removed |

Each event is one short-lived `ufo --status-hook --provider deepseek` process; the light itself is
decided inside UFO. Nothing is buffered here, and no token ever leaves this machine through the
bridge except the cumulative usage numbers UFO already displays.

## Requirements

- UFO with the `deepseek` hook adapter (the version in this repository; 1.0.3 and older answer
  `no hook adapter for Deepseek`).
- This Harness at `0.4.0-rc.2` or newer within the `0.4` line (`engines.dsh`). The bridge reaches
  the root context through the `Context.root` symbol (`Symbol.for('cordis.root')`), which the
  bundled cordis 4.3.0 still provides; an older Harness is outside the supported range and its
  compatibility verdict rejects the row.
- `ufo` on `PATH`, or set `command` in the row's `config` to the executable's full path — useful
  while testing a development build.

## Install

1. **Plugins** → **Add plugin** → pick this directory (`reference/dsh-ufo-plugin/` in the UFO
   repository), or install it from a local path with your Harness's plugin manager.
2. Enable the row if it arrives disabled.
3. Install it **once per profile you use** (`desktop` and `web` are separate Harness profiles with
   separate processes; a plugin only sees its own process's sessions).

## Verify

1. Run a turn in any session. The UFO light should turn green.
2. Ask the agent something that makes it call `ask_user_question`, or trigger an approval. The
   light should turn yellow within a second, and back to green once you answer.
3. UFO's **status log** (`转灯日志`) should show `light_transition` rows whose `source` is `hook`.

No row at all means the bridge never called the hook. Check the row is still **active** in
**Plugins** first: when `apply` throws, the Harness marks the row inactive, never retries, and never
spawns the hook — a Harness upgrade that changes a Cordis API looks exactly like that.

## Limits

- **No plugin, no light.** UFO's own projection-cache reader was removed when this bridge landed;
  if the bridge is not installed (or points at a UFO build without the `deepseek` adapter), DSH
  sessions have no light at all. That is deliberate: two event sources would fight over the same
  session.
- **Endpoint is provider-level.** The reported `base_url` is the Harness provider directory's
  `defaultBaseURL`; a `baseURL` override in your own provider profile, or a model-specific endpoint,
  is not visible to the plugin and is resolved by UFO's profile reader instead.
- **Subagents are not reported** (yet): their events share the parent session, and the bridge does
  not send `agent_id`.
- The bridge spawns one process per light-relevant event (a handful per turn). It never blocks the
  session: dispatch is fire-and-forget and a 3 s watchdog kills a stuck hook.
