#!/usr/bin/env node
// Render docs/showcase/profile-banner/index.html to an animated GIF.
//
//   npm i --no-save playwright-core     (or set PLAYWRIGHT_CORE to an existing install)
//   node docs/showcase/profile-banner/render.mjs --out voxy-profile-banner.gif [--scale 2] [--fps 15]
//
// Needs a Chromium executable (CHROME_PATH, or a Playwright-managed browser) and ffmpeg on PATH.
// Frames are deterministic: the page seeds Math.random and advances a fixed-step clock per frame.
import { createServer } from 'node:http';
import { readFile, mkdir, writeFile, rm } from 'node:fs/promises';
import { spawnSync } from 'node:child_process';
import { dirname, join, extname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const here = dirname(fileURLToPath(import.meta.url));
const docsRoot = resolve(here, '..', '..');
const args = Object.fromEntries(process.argv.slice(2).reduce((a, v, i, arr) => (v.startsWith('--') ? [...a, [v.slice(2), arr[i + 1]]] : a), []));
const out = resolve(args.out || 'voxy-profile-banner.gif');
const scale = Number(args.scale || 2);
const fps = Number(args.fps || 15);
const colors = Number(args.colors || 256);
const width = Number(args.width || 0); // optional downscale of the rendered frames (lanczos)
const dither = args.dither || 'bayer:bayer_scale=3';
const framesDir = resolve(args.frames || join(dirname(out), '.voxy-frames'));

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');

const MIME = { '.html': 'text/html', '.js': 'text/javascript', '.png': 'image/png', '.jpg': 'image/jpeg' };
const server = createServer(async (req, res) => {
  try {
    const p = resolve(docsRoot, '.' + decodeURIComponent(new URL(req.url, 'http://x').pathname));
    if (!p.startsWith(docsRoot)) throw new Error('outside root');
    const body = await readFile(p);
    res.writeHead(200, { 'content-type': MIME[extname(p)] || 'application/octet-stream' });
    res.end(body);
  } catch { res.writeHead(404); res.end(); }
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const url = `http://127.0.0.1:${server.address().port}/showcase/profile-banner/index.html?scale=${scale}&fps=${fps}`;

const browser = await chromium.launch({ executablePath: process.env.CHROME_PATH || undefined });
const page = await browser.newPage({ viewport: { width: 1200, height: 500 }, deviceScaleFactor: 1 });
page.on('pageerror', (e) => console.error('pageerror', e));
await page.goto(url);
const info = await page.evaluate(() => window.ready);
console.log('composition', info);

await rm(framesDir, { recursive: true, force: true });
await mkdir(framesDir, { recursive: true });
for (let i = 0; i < info.frames; i++) {
  const data = await page.evaluate(() => window.renderFrame());
  await writeFile(join(framesDir, `f${String(i).padStart(4, '0')}.png`), Buffer.from(data.split(',')[1], 'base64'));
}
await browser.close();
server.close();

// Two-pass palette GIF: one global palette, only changed rectangles re-encoded per frame.
const pattern = join(framesDir, 'f%04d.png');
const palette = join(framesDir, 'palette.png');
const run = (a) => { const r = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-y', ...a], { stdio: 'inherit' }); if (r.status) process.exit(r.status); };
const scaleF = width ? `scale=${width}:-1:flags=lanczos,` : '';
run(['-framerate', String(fps), '-i', pattern, '-vf', `${scaleF}palettegen=max_colors=${colors}:stats_mode=diff`, palette]);
const useGraph = width ? `[0:v]scale=${width}:-1:flags=lanczos[s];[s][1:v]` : '[0:v][1:v]';
run(['-framerate', String(fps), '-i', pattern, '-i', palette, '-lavfi', `${useGraph}paletteuse=dither=${dither}:diff_mode=rectangle`, '-loop', '0', out]);
console.log('wrote', out);
