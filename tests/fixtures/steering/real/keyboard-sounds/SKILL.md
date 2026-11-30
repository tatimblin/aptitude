---
name: keyboard-sounds
description: Adds real recorded mechanical keyboard sounds to a video. Use when a video shows typing (a terminal, a prompt, a code editor, a search box) and needs key sounds, when key clicks sound fake or repetitive, or when asked for "keyboard sounds" or "typing sounds". Cuts Mechvibes packs into a press and release clip per key and places them on each keystroke with a human typing rhythm, by an ffmpeg CLI or a Remotion adapter, with licence checks. Not for UI click or notification sounds, music, or effects for model output streaming onto the screen.
license: MIT
compatibility: Node.js 18+ and ffmpeg for scripts/cut-pack.mjs (network access to fetch bundled packs); Node.js 22.18+ for scripts/mix-keys.mjs and the tests (TypeScript type stripping); @remotion/media for the Remotion adapter.
---

<!-- Last reviewed: 2026-11-27 -->

# Keyboard sounds

Fake key sounds (one sample on every key, no release, a machine-gun rhythm) ruin a typing shot, so this skill
uses real recordings: `scripts/cut-pack.mjs` cuts a Mechvibes pack into one press and one release clip per W3C
`KeyboardEvent.code`. `planClicks()` in `assets/plan.ts` turns key strokes into a seeded plan of those clips.
Two adapters render that plan:

- **Any video:** `scripts/mix-keys.mjs` mixes the clips into a WAV with ffmpeg, to the sample, and can lay it onto
  an MP4.
- **Remotion:** `assets/KeyClicks.tsx` plays each clip in a `<Sequence>` on its frame (whole frames only: see Gotchas).

Strokes come from anything that knows what was typed: `typedStrokes()` (a seeded human typing rhythm fitted to
136 million recorded keystrokes, `assets/rhythm.ts`), `navStrokes()` for arrows and Enter in a TUI, a terminal
recorder's log, or your own list of `{ t, code }`. No audio ships with this skill;
you fetch a pack and check its licence (step 1).

## Paths

Resolve this skill's directory once: the directory this SKILL.md was loaded from (in a Claude Code plugin,
`${CLAUDE_PLUGIN_ROOT}`):

```bash
SKILL_DIR=/absolute/path/to/keyboard-sounds   # the directory containing this SKILL.md
```

## Workflow

1. **Choose a pack and check its licence** (read [references/licensing.md](references/licensing.md) first):
   - The packs bundled in the Mechvibes repo are MIT. `node "$SKILL_DIR"/scripts/cut-pack.mjs --list` names them.
     A good default for a "thocky" product video is `topre-purple-hybrid-pbt`; `eg-oreo` is softer and creamier.
   - mechvibes.com packs are mostly community uploads cut from someone else's recording. If the description names
     a different recorder, get permission before publishing, and credit them either way.
2. **Cut the pack** (node 18+, ffmpeg). Clips and `keys.json` land in `<out>/<pack>/`, ~1.5–2.5 MB a pack:
   ```bash
   node "$SKILL_DIR"/scripts/cut-pack.mjs topre-purple-hybrid-pbt --out public/sfx/keys
   node "$SKILL_DIR"/scripts/cut-pack.mjs --dir ~/Downloads/pack my-pack --licence CC-BY-4.0 --publishable
   ```
   `keys.json` records the `licence` and whether the pack is `publishable` (true for the bundled MIT packs; for a
   `--dir` pack only when you pass both flags). Commit cut clips only if the licence allows it; never commit a
   pack's zip into a public repo of tools or skills.
3. **Make the strokes.** Each is `{ t, code }` (seconds) or `{ frame, code }` (with an fps); `code` is a
   `KeyboardEvent.code` such as `KeyA`, `Enter`, `ArrowUp`, or `'Unidentified'`; an optional `hold` (ms) sets the
   release. For typed text, use `typedStrokes(text, startFrame, fps, 'fluent')` (a preset name, a seed, or
   `{ preset, seed }`) or `mix-keys.mjs --text`; its strokes carry `frame`, `t` (to the ms) and `hold`. For menus,
   `navStrokes(['Down', 'Down', 'Enter'], startFrame, fps)`. For typos, `times()` or `frames()` in `rhythm.ts`
   return the key sequence with the slips and Backspaces; map it with `codeForChar()`.
4. **Render them**, with one of the adapters:
   - **Any video** (node 22.18+, ffmpeg; screen recordings, asciinema, another editor):
     ```bash
     node "$SKILL_DIR"/scripts/mix-keys.mjs --pack public/sfx/keys/eg-oreo --text 'git status\n' --start 1.2 \
       --out keys.wav --video demo.mp4 --mux demo-keys.mp4
     node "$SKILL_DIR"/scripts/mix-keys.mjs --pack public/sfx/keys/eg-oreo --strokes strokes.json --out keys.wav
     ```
     `--video`/`--mux` mixes the keys onto the video's audio, or adds them as its track if it has none.
     `--dry-run` prints the ffmpeg commands.
   - **Remotion** (needs `@remotion/media`): copy the assets and use one timeline for picture and sound.
     ```bash
     npx remotion add @remotion/media
     cp "$SKILL_DIR"/assets/{KeyClicks.tsx,plan.ts,keycodes.ts,typing.ts,rhythm.ts} src/components/
     ```
     ```tsx
     import { useVideoConfig } from 'remotion';
     import { KeyClicks } from './components/KeyClicks';
     import { typingFrames, typedStrokes } from './components/typing';

     const TEXT = '/room\n';
     export const Prompt: React.FC = () => {
       const { fps } = useVideoConfig();
       const rhythm = { preset: 'fluent', seed: 'prompt' } as const;
       const at = typingFrames(TEXT, 90, fps, rhythm);         // frame of each character, for the picture
       const strokes = typedStrokes(TEXT, 90, fps, rhythm);    // the same frames, with key codes, for the sound
       return (
         <>
           <TypedText text={TEXT} at={at} />                    {/* your renderer: char i shows from at[i] */}
           <KeyClicks strokes={strokes} pack="sfx/keys/topre-purple-hybrid-pbt" volume={0.8} />
         </>
       );
     };
     ```
     Pass the pack's `keys.json` `codes` as `codes` so keys it lacks fall back to `fallback` (default `KeyJ`), and
     its `silent` as `silent` so silent clips are skipped (cut-pack warns about them).
   **Typing speed.** Pick a preset, not a rate. `m` is the median gap between two letters; the rate the viewer
   hears is lower, because word starts, capitals, symbols and pauses take longer:

   | Preset | m | Heard (prose) | Sounds like |
   |---|---|---|---|
   | `considered` | 150 ms | ≈4.9 chars/s | composing a prompt: clause pauses, 1 typo per 100 characters (`typedStrokes` never types one) |
   | `fluent` (default) | 105 ms | ≈7.2 chars/s | a developer typing a command they know |
   | `fast` | 88 ms | ≈8.7 chars/s | the top few percent of typists |

   m never goes below 75 ms (≈10 chars/s, the edge of human). `cps` still works as a *base* rate
   (`m = 1000 / (cps × 0.95)`): `cps: 9` is heard at about 6.5 chars/s, `cps: 14` at about 9.6. Shell commands,
   with their flags, paths and symbol boundaries, are heard about 15% slower than prose. Above ≈10 chars/s
   typing reads as a macro. To make a typed beat shorter, cut the middle of the line or speed the whole shot up
   uniformly under a speed badge; don't raise the rate. A 12–20 chars/s type-on is a different thing: a stylised
   reveal for a title or URL, not someone typing. Keep it for titles, and don't present it as human typing.
5. **Mix it** under the rest of the soundtrack ([references/mixing.md](references/mixing.md)): keys are the
   foreground during typing, about 6–10 dB above an ambient bed; nothing plays over them but the bed.
6. **Verify** the render: loudness and onsets, with the commands in [references/mixing.md](references/mixing.md).
   Then listen on a phone speaker and on headphones; the release click should be audible but quieter.

## API

The public surface is small and typed: `KeyStroke` and `codeForChar()` (`keycodes.ts`), `planClicks()`
(`plan.ts`), `typingFrames()`/`typedStrokes()`/`navStrokes()` (`typing.ts`), the typing model's `delays()`,
`times()`, `frames()` and `navDelays()` with its presets (`rhythm.ts`), `<KeyClicks>`, and the two CLIs with their flags,
outputs and exit codes. [references/api.md](references/api.md) has the signatures, props, flags and the
`keys.json` schema. Nothing here imports another skill: other tools connect by handing over `KeyStroke[]`.

## Gotchas

- **30 fps quantises clicks to 33 ms.** Remotion starts clips on whole frames, so the rhythm's gaps collapse onto
  67, 100 and 133 ms, each off by more than the ~6 ms the ear hears; render at 60 fps or lay in a `mix-keys.mjs`
  WAV, which places clips to the sample.
- **A fractional `<Sequence from>` cuts the attack instead of delaying it**, because `@remotion/media` extracts
  audio per whole output frame; it does not fix quantisation.
- **Some packs have silent clips; pass `keys.json`'s `silent` to `<KeyClicks>`.** Otherwise a silent press
  plays nothing; with it, a silent press plays `fallback` and a silent release is skipped (`mix-keys.mjs` reads it
  from the pack itself).
- **Synthesized clicks don't convince**: noise bursts read as fake, so use recorded packs only.
- **Model output streaming onto the screen is not typing**, so give it no key sounds.
- **Keep keys sounding when the typed line is out of frame or cut around**: the sound proves the typing while the
  picture moves on. Every key press the viewer sees should click, Enter on an approval included.
- Each stroke plays its own key's recording, so letters never repeat one sample. Space and Enter play at full
  `volume`, other presses vary within `spread`, and releases play at 80% of their press.
