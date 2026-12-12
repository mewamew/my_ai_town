// 按镜头单把录像拍成视频：在无头 Chrome 里用游戏自己的画面重演录像（game.html?replay），一帧一帧往前走、
// 按镜头单摆机位、截图，交给 ffmpeg 拼成 mp4；同时出台词、心声两份字幕和一张样片图（抽几帧拼成一张，
// 用来检查有没有被挡、出画）。世界不开、模型不调，同一段拍多少遍都一样。
//
//   node scripts/replay/shoot.mjs <镜头单.json> [--draft] [--out 目录] [--base http://127.0.0.1:5174]
//
// --draft 出小样：1280×720、30 帧，几分钟就好；不加是成片：镜头单里的尺寸和帧率（缺省 3840×2160、60 帧）。
// --base 是正在跑的前端（pnpm dev 或 preview），缺省 5174。小镇目录按 AI_TOWN_HOME（或系统默认）找。
//
// 镜头单（距离单位是米，角度是度，时刻是录像里的小镇时钟或离这一卷开头的毫秒）：
// {
//   "town": "town-6e07…", "reel": "20261107T044056Z",       // reel 不写用最新的一卷
//   "size": [3840, 2160], "fps": 60,
//   "ui": { "names": true, "bubbles": true },                // 名字、头顶气泡留不留，缺省都留
//   "clips": [{
//     "name": "03_林晚等周屿_推拉", "from": "D2 05:42", "seconds": 15,
//     "camera": [
//       { "at": 0, "set": { "follow": "林晚", "width": 8, "yaw": 40, "pitch": 44 }, "focus": "林晚", "blur": "cinema" },
//       { "at": 4, "move": { "at": "center", "width": "all", "yaw": 0, "pitch": 36 }, "seconds": 3, "focus": null },
//       { "at": 7, "move": { "follow": "周屿", "width": 14 }, "seconds": 3, "focus": "周屿" }
//     ]
//   }]
// }
// 机位：follow 跟住谁（名字或编号）；at 对准哪（[x, y] 米、"center" 地图中间，或某人此刻站的地方）；
// width 画面横着看得见多少米（"all" 整张图）；yaw 转角，pitch 俯角（30–82）。move 用 seconds 秒慢起慢停地过去。
// focus 景深对准谁，他在屋里时那间屋子掀开屋顶；拍屋里的戏要给 focus，不然屋顶多半盖着。
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import fs from 'node:fs'
import path from 'node:path'
import { pipeline } from 'node:stream/promises'
import { ANGLES, launch, sleep } from './chrome.mjs'
import { loadMap, loadReel, scriptOf, segmentsFor, timeOfClock, townName } from './reels.mjs'

const args = process.argv.slice(2)
const option = (name, fallback) => {
  const i = args.indexOf(name)
  return i >= 0 ? args[i + 1] : fallback
}
const listFile = args.find(
  (a, i) => !a.startsWith('--') && !['--out', '--base'].includes(args[i - 1])
)
if (!listFile) {
  console.error(
    '用法：node scripts/replay/shoot.mjs <镜头单.json> [--draft] [--out 目录] [--base 地址]'
  )
  process.exit(2)
}
const draft = args.includes('--draft')
const list = JSON.parse(fs.readFileSync(listFile, 'utf8'))
const out = path.resolve(option('--out', path.dirname(path.resolve(listFile))))
const base = option('--base', 'http://127.0.0.1:5174').replace(/\/$/, '')
const [width, height] = draft ? [1280, 720] : (list.size ?? [3840, 2160])
const fps = draft ? 30 : (list.fps ?? 60)
if (!Number.isFinite(fps) || fps <= 0) throw Error('帧率必须大于 0')
if (![width, height].every((n) => Number.isSafeInteger(n) && n > 0 && n % 2 === 0))
  throw Error('视频宽高必须是正偶数')
const frame = 1000 / fps
const frameCount = (ms) => Math.round((ms / 1000) * fps)
/** 开拍前先空走这么久：人、气泡、镜头都就位了再截 */
const PREROLL_MS = 2000

if (spawnSync('ffmpeg', ['-version']).status !== 0)
  throw Error('要先装 ffmpeg（brew install ffmpeg）')
fs.mkdirSync(out, { recursive: true })
const reel = loadReel(list.town, list.reel)
const map = loadMap(list.town, reel.header.map_hash)
const metre = map.spatial?.svg_units_per_metre ?? 12
const canvas = map.layout.canvas
const { beats } = scriptOf(reel)

for (const clip of list.clips) {
  const started = Date.now()
  const from = typeof clip.from === 'number' ? clip.from : timeOfClock(reel, clip.from)
  const ms = clip.seconds * 1000
  const name = (clip.name ?? `clip_${from}`) + (draft ? '_小样' : '')
  const frames = frameCount(ms)
  if (from < 0 || !(from + frame > from) || !Number.isSafeInteger(frames) || frames < 1)
    throw Error(`「${name}」起点不能为负，时长至少要能拍出一帧`)
  const outputs = ['.台词.srt', '.心声.srt', '.样片.jpg', '.mp4'].map((suffix) => {
    const file = path.join(out, name + suffix)
    const existing = fs.lstatSync(file, { throwIfNoEntry: false })
    if (existing && !existing.isFile()) throw Error(`不能覆盖非普通文件：${file}`)
    return { file, suffix }
  })
  console.log(
    `拍 ${name}：录像 ${(from / 1000).toFixed(1)} 秒起 ${clip.seconds} 秒，${width}×${height} ${fps} 帧`
  )
  // 切机位时可能才发现指定的人已经离场。先在同一目录拍完，失败不覆盖上次的成片。
  const scratch = fs.mkdtempSync(path.join(out, '.shoot-'))
  try {
    const stem = path.join(scratch, 'clip')
    await shootWithWebGl(clip, from, ms, stem)
    writeSubtitles(stem, from, ms)
    sheet(stem, clip.seconds)
    for (const { file, suffix } of outputs) fs.renameSync(stem + suffix, file)
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true })
  }
  console.log(
    `  好了：${path.join(out, name)}.mp4（用了 ${Math.round((Date.now() - started) / 1000)} 秒）`
  )
}

/** 依次换图形后端开页；立体场景建不起来（退回了平面地图）就换下一个，都不行就报错退出，不拍假画面 */
async function shootWithWebGl(clip, from, ms, stem) {
  for (const angle of ANGLES) {
    const chrome = await launch(angle)
    try {
      if (await shoot(chrome, clip, from, ms, stem)) return
      console.log(`  用 ${angle} 建不起 WebGL，页面退回了平面地图，换下一个图形后端`)
    } finally {
      await chrome.close()
    }
  }
  console.error(`无头 Chrome 用 ${ANGLES.join('、')} 都建不起 WebGL，拍不了 HD-2D 画面`)
  process.exit(1)
}

/** 拍一段；立体场景没建起来时什么也不拍，返回 false */
async function shoot(chrome, clip, from, ms, stem) {
  const { send, evaluate } = chrome
  await send('Page.enable')
  await send('Emulation.setDeviceMetricsOverride', {
    width,
    height,
    deviceScaleFactor: 1,
    mobile: false,
  })
  // 画质开到高，失焦模糊先按「轻」，镜头单里可以改
  await send('Page.addScriptToEvaluateOnNewDocument', {
    source: `try { localStorage.setItem('town-2d:hd-quality', 'high'); localStorage.setItem('town-2d:hd-blur', 'light') } catch {}`,
  })
  await send('Page.navigate', {
    url: `${base}/game.html?map=${encodeURIComponent(list.town)}&replay=1`,
  })
  await until(() => evaluate('!!window.__replay'), '页面没有进入重演模式（前端是不是旧的？）')
  const start = Math.max(0, from - PREROLL_MS)
  const input = {
    name: townName(list.town),
    map,
    segments: segmentsFor(reel, start, from + ms).map((s) => s.text),
    start,
  }
  await evaluate(`window.__replay.provide(${JSON.stringify(input)})`)
  await until(() => evaluate('!!window.director'), '画面没有建起来', 120000)
  // 立体场景建好时地图的 svg 带 hd2d；退回平面地图时没有
  if (!(await evaluate("!!document.querySelector('svg.hd2d')"))) return false
  const ui = { clean: true, names: true, bubbles: true, ...list.ui }
  await evaluate(`director.ui(${JSON.stringify(ui)}); director.hold()`)
  /** 镜头单里的机位（米）→ 页面里的机位（地图单位） */
  const aimOf = async (aim, idOf) => {
    const next = {}
    if (aim.follow) next.follow = idOf(aim.follow)
    if (aim.at === 'center') next.at = [canvas.width / 2, canvas.height / 2]
    else if (Array.isArray(aim.at)) next.at = [aim.at[0] * metre, aim.at[1] * metre]
    else if (typeof aim.at === 'string') {
      next.at = await evaluate(`director.position(${JSON.stringify(idOf(aim.at))})`)
      if (!next.at) throw Error(`「${aim.at}」此刻不在画面里，对不准`)
    }
    if (aim.width === 'all')
      next.width = Math.max(canvas.width, canvas.height * (width / height)) * 1.06
    else if (aim.width !== undefined) next.width = aim.width * metre
    if (aim.yaw !== undefined) next.yaw = aim.yaw
    if (aim.pitch !== undefined) next.pitch = aim.pitch
    return next
  }
  const cues = [...(clip.camera ?? [])].sort((a, b) => (a.at ?? 0) - (b.at ?? 0))
  let cue = 0
  /** 到点的机位指令都做掉；clipMs 是这段视频里的毫秒 */
  const direct = async (clipMs) => {
    if (clipMs > 0 && (cue >= cues.length || (cues[cue].at ?? 0) * 1000 > clipMs)) return
    // 空走期间和两个机位之间都可能有人入住或离开，按画面此刻的名册对准人。
    const people = await evaluate('director.residents()')
    const idOf = (who) => {
      const found = people.find((p) => p.id === who || p.name === who)
      if (!found) throw Error(`录像里此刻没有「${who}」：${people.map((p) => p.name).join('、')}`)
      return found.id
    }
    while (cue < cues.length && (cues[cue].at ?? 0) * 1000 <= clipMs) {
      const c = cues[cue++]
      if (c.set) await evaluate(`director.camera(${JSON.stringify(await aimOf(c.set, idOf))})`)
      if (c.move)
        await evaluate(
          `director.move(${JSON.stringify(await aimOf(c.move, idOf))}, ${c.seconds ?? 2}, ${JSON.stringify(c.curve ?? 'smooth')})`
        )
      if ('focus' in c)
        await evaluate(`director.focus(${JSON.stringify(c.focus ? idOf(c.focus) : null)})`)
      if (c.blur) await evaluate(`director.blur(${JSON.stringify(c.blur)})`)
    }
    await evaluate('director.step(0)')
  }
  for (let t = start; t < from; t += frame)
    await evaluate(`director.step(${Math.min(frame, from - t)})`)
  // 空走期间如果有第一位村民入住，页面会自动选中他，再清一次脚下的光圈。
  if (ui.clean) await evaluate('director.ui({clean:true})')
  await direct(0)
  const ffmpeg = spawn(
    'ffmpeg',
    [
      ...[
        '-y',
        '-loglevel',
        'error',
        '-f',
        'image2pipe',
        '-framerate',
        String(fps),
        '-c:v',
        'mjpeg',
      ],
      ...['-i', '-', '-c:v', 'libx264', '-pix_fmt', 'yuv420p'],
      ...(draft ? ['-crf', '23', '-preset', 'veryfast'] : ['-crf', '14', '-preset', 'slow']),
      ...['-movflags', '+faststart', '-timecode', timecode(from), `${stem}.mp4`],
    ],
    { stdio: ['pipe', 'inherit', 'inherit'] }
  )
  async function* capture() {
    const frames = frameCount(ms)
    for (let i = 0; i < frames; i++) {
      if (i > 0) {
        await evaluate(`director.step(${frame})`)
        await direct(i * frame)
      }
      const shot = await send('Page.captureScreenshot', {
        format: 'jpeg',
        quality: draft ? 85 : 95,
      })
      yield Buffer.from(shot.data, 'base64')
      if (i % fps === 0) process.stdout.write(`\r  ${Math.round((i / frames) * 100)}%`)
    }
  }
  // 拍摄中途出错也要关闭管道并等编码器退出，不能在它还写文件时清理临时目录。
  const [encoder, frames] = await Promise.allSettled([
    once(ffmpeg, 'close'),
    pipeline(capture(), ffmpeg.stdin),
  ])
  if (encoder.status === 'rejected') throw encoder.reason
  if (frames.status === 'rejected') throw frames.reason
  if (encoder.value[0] !== 0) throw Error(`ffmpeg 退出码 ${encoder.value[0]}`)
  process.stdout.write('\r')
  return true
}

/** 台词和心声各出一份 SRT（时刻按这段视频算），名字写在前面；字幕不烧进画面，进 PR 的字幕轨 */
function writeSubtitles(stem, from, ms) {
  for (const [kind, label, suffix] of [
    ['speech', '', '台词'],
    ['thought', '（心想）', '心声'],
  ]) {
    const lifetime = 4500
    const lines = beats.filter((b) => b.kind === kind && b.t > from - lifetime && b.t < from + ms)
    // 台词到下一句（谁说的都算）就换；心声只被同一个人的下一个想法换掉。先按说出口的那一刻算
    // 什么时候换，再裁进这段视频：开拍前已经被换掉的不出现，不会几句挤在开头一起冒出来
    const next = new Map()
    const entries = lines.reverse().map((b) => {
      const said = b.t - from
      const key = kind === 'speech' ? '' : b.id
      const end = Math.min(ms, said + lifetime, Math.max(said + 1500, next.get(key) ?? Infinity))
      next.set(key, said)
      return { begin: Math.max(0, said), end, text: `${b.who}${label}：${b.text}` }
    })
    const srt = entries
      .reverse()
      .filter((e) => e.end > e.begin)
      .map((e, i) => `${i + 1}\n${srtTime(e.begin)} --> ${srtTime(e.end)}\n${e.text}\n`)
      .join('\n')
    fs.writeFileSync(`${stem}.${suffix}.srt`, srt)
  }
}

/** 样片图：整段均匀抽 8 帧拼成 4×2 一张，给自查和过目用 */
function sheet(stem, seconds) {
  const video = `${stem}.mp4`
  const result = spawnSync('ffmpeg', [
    ...['-y', '-loglevel', 'error', '-i', video],
    ...['-vf', `fps=8/${seconds},scale=640:-2,tile=4x2:padding=6:color=white`],
    ...['-frames:v', '1', '-q:v', '3', `${stem}.样片.jpg`],
  ])
  if (result.error) throw result.error
  if (result.status !== 0) throw Error(`生成样片失败：${result.stderr.toString().trim()}`)
  if (!fs.existsSync(`${stem}.样片.jpg`)) throw Error('未生成样片，请检查片段长度')
}

function srtTime(ms) {
  const h = Math.floor(ms / 3600000)
  const m = Math.floor(ms / 60000) % 60
  const s = Math.floor(ms / 1000) % 60
  const pad = (n, w = 2) => String(n).padStart(w, '0')
  return `${pad(h)}:${pad(m)}:${pad(s)},${pad(Math.floor(ms % 1000), 3)}`
}

/** 素材的时间码按录像里的时刻写，同一段拍的几个机位在 PR 里按时间码就能对齐 */
function timecode(ms) {
  const total = Math.floor(ms / 1000)
  const pad = (n) => String(n).padStart(2, '0')
  const frames = Math.floor(((ms % 1000) / 1000) * fps)
  return `${pad(Math.floor(total / 3600))}:${pad(Math.floor(total / 60) % 60)}:${pad(total % 60)}:${pad(frames)}`
}

async function until(check, failure, timeout = 30000) {
  const deadline = Date.now() + timeout
  while (Date.now() < deadline) {
    if (await check().catch(() => false)) return
    await sleep(200)
  }
  throw Error(failure)
}
