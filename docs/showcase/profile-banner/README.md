# Voxy profile banner

Source for the animated banner shown on the
[DCC-MCP organization profile](https://github.com/dcc-mcp). The output file is
`profile/dcc-mcp-voxy-banner.gif` in [`dcc-mcp/.github`](https://github.com/dcc-mcp/.github).

It reuses the interaction design from
[`voxy-companion-spec.html`](../../voxy-companion-spec.html) and the real DCC captures in
[`docs/assets/dcc`](../../assets/dcc). In a 12-second loop, the Lead Voxy runs one full ORAV
cycle across Blender, Houdini and Unreal Engine:

| Time | Phase | What the banner shows |
| --- | --- | --- |
| 0.0–1.0 s | Perched | The Lead sits in its ear-tab island on the gateway rail and idles. |
| 1.0–2.8 s | Observe | A laser scan, viewfinder corners and a shutter flash play on all three windows. |
| 2.8–4.9 s | Plan + handoff | Chips for Rig, Param and Lookdev appear. Three specialists split off from the Lead and fly along dotted handoff arcs. |
| 4.9–8.45 s | Act | Rig clicks `forearm.L` with a control ray. Param types `1.25` into a magnified Uniform Scale field. Lookdev checks the crystal while a Lumen progress ring fills. |
| 8.45–10.6 s | Verify + done | Read-back pulses travel along the rail, green check badges appear, and everyone cheers with voxel confetti. |
| 10.6–12.0 s | Merge | The specialists fly back into the Lead, which returns to its perched state, so the loop restarts cleanly. |

## Files

- `index.html` is the deterministic canvas composition (1086 × 362 logical px, drawn at 2×).
  Open it in a browser with `?live=1` for a real-time preview, or with `?t=6.5` to freeze one moment.
- `voxy-core.js` holds the `Voxy` class and `drawEdgeTab`, copied verbatim from the companion spec.
  When the anatomy changes, copy it again from the spec.
- `dcc-mcp-logo-wordmark.png` is a crop of the organization logo.
- `render.mjs` renders every frame in headless Chromium and encodes a two-pass palette GIF with ffmpeg.

## Render

```bash
npm i --no-save playwright-core        # or point PLAYWRIGHT_CORE at an existing install
CHROME_PATH=/path/to/chromium node docs/showcase/profile-banner/render.mjs \
  --out ../.github/profile/dcc-mcp-voxy-banner.gif
```

The defaults are `--scale 2 --fps 15`, which gives a 2172 × 724 GIF (the same size as
`dcc-mcp-pipeline-banner.png`) of about 4–5 MB. Use `--width 1448` for a lighter file.
Use `--dither sierra2_4a` for smoother gradients, at about four times the file size.
