import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { webcrypto } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import zlib from 'node:zlib';

const TOOL_ROOT = path.resolve(new URL('..', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1'));
const STUDIO_ROOT = process.env.LED_STUDIO_ROOT
  ? path.resolve(process.env.LED_STUDIO_ROOT)
  : path.resolve(TOOL_ROOT, '../led-stage-studio');
const CLI_EXE = process.env.MESH_OPT_CLI_EXE
  ? path.resolve(process.env.MESH_OPT_CLI_EXE)
  : process.env.CARGO_TARGET_DIR
    ? path.join(path.resolve(process.env.CARGO_TARGET_DIR), 'release/mesh-opt-cli.exe')
    : path.join(TOOL_ROOT, 'target/release/mesh-opt-cli.exe');

function toWinPath(p) {
  if (process.platform === 'linux' && p.startsWith('/mnt/')) {
    const drive = p[5].toUpperCase();
    return `${drive}:${p.slice(6).replace(/\//g, '\\')}`;
  }
  return p;
}

function runCli(args, extraEnv = undefined) {
  const opts = {
    encoding: 'utf8',
    ...(extraEnv ? { env: { ...process.env, ...extraEnv } } : {}),
  };
  if (process.platform === 'linux') {
    if (extraEnv) {
      const envKeys = Object.keys(extraEnv);
      const prev = process.env.WSLENV || '';
      opts.env.WSLENV = [prev, ...envKeys].filter(Boolean).join(':');
    }
    return execFileSync('win-exec', [toWinPath(CLI_EXE), ...args], opts);
  }
  return execFileSync(CLI_EXE, args, opts);
}

function makePngBytes(w, h) {
  function crc32(buf) {
    let c = 0xffffffff;
    for (let i = 0; i < buf.length; i++) {
      c ^= buf[i];
      for (let k = 0; k < 8; k++) c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    }
    return (c ^ 0xffffffff) >>> 0;
  }
  function chunk(type, data) {
    const len = Buffer.alloc(4);
    len.writeUInt32BE(data.length, 0);
    const t = Buffer.from(type, 'ascii');
    const crc = Buffer.alloc(4);
    crc.writeUInt32BE(crc32(Buffer.concat([t, data])), 0);
    return Buffer.concat([len, t, data, crc]);
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0);
  ihdr.writeUInt32BE(h, 4);
  ihdr[8] = 8;
  ihdr[9] = 6;
  const raw = Buffer.alloc((w * 4 + 1) * h);
  for (let y = 0; y < h; y++) {
    const row = y * (w * 4 + 1);
    raw[row] = 0;
    for (let x = 0; x < w; x++) {
      const p = row + 1 + x * 4;
      raw[p] = (x * 5) & 255;
      raw[p + 1] = (y * 3) & 255;
      raw[p + 2] = 200;
      raw[p + 3] = 255;
    }
  }
  return Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    chunk('IHDR', ihdr),
    chunk('IDAT', zlib.deflateSync(raw)),
    chunk('IEND', Buffer.alloc(0)),
  ]);
}

function makeDenseSphereBuffers(latBands = 28, lonBands = 48) {
  const pos = [];
  const nrm = [];
  const uv = [];
  const idx = [];
  for (let i = 0; i <= latBands; i++) {
    for (let j = 0; j <= lonBands; j++) {
      const theta = (i / latBands) * Math.PI;
      const phi = (j / lonBands) * Math.PI * 2;
      const ripple = 1 + 0.05 * Math.sin(theta * 5) * Math.cos(phi * 5);
      const nx = Math.sin(theta) * Math.cos(phi);
      const ny = Math.cos(theta);
      const nz = Math.sin(theta) * Math.sin(phi);
      pos.push(nx * ripple, ny * ripple + 1.5, nz * ripple);
      nrm.push(nx, ny, nz);
      uv.push(j / lonBands, i / latBands);
    }
  }
  const stride = lonBands + 1;
  for (let i = 0; i < latBands; i++) {
    for (let j = 0; j < lonBands; j++) {
      const a = i * stride + j;
      const b = a + 1;
      const c = a + stride;
      const d = c + 1;
      idx.push(a, b, d, a, d, c);
    }
  }
  return {
    pos: new Float32Array(pos),
    nrm: new Float32Array(nrm),
    uv: new Float32Array(uv),
    idx: new Uint32Array(idx),
  };
}

function makePlanarLedBuffers() {
  const pos = [];
  const nrm = [];
  const uv = [];
  const idx = [];
  for (let r = 0; r <= 4; r++) {
    for (let c = 0; c <= 4; c++) {
      const u = c / 4;
      const v = r / 4;
      pos.push(u * 8 - 4, v * 4, 0.02);
      nrm.push(0, 0, 1);
      uv.push(u, v);
    }
  }
  for (let r = 0; r < 4; r++) {
    for (let c = 0; c < 4; c++) {
      const a = r * 5 + c;
      const b = a + 1;
      const d = a + 5;
      const e = d + 1;
      idx.push(a, b, e, a, e, d);
    }
  }
  return {
    pos: new Float32Array(pos),
    nrm: new Float32Array(nrm),
    uv: new Float32Array(uv),
    idx: new Uint32Array(idx),
  };
}

function buildTexturedFixtureGlb(outPath) {
  const sphere = makeDenseSphereBuffers(28, 48); // 2,688 tris
  const led = makePlanarLedBuffers();          // 32 tris
  const png = makePngBytes(256, 128);

  const chunks = [];
  let off = 0;
  const push = (buf) => {
    const u8 = Buffer.from(buf.buffer || buf, buf.byteOffset || 0, buf.byteLength);
    const pad = (4 - (u8.length & 3)) & 3;
    const res = { offset: off, byteLength: u8.length };
    chunks.push(u8);
    if (pad) chunks.push(Buffer.alloc(pad));
    off += u8.length + pad;
    return res;
  };

  const sPos = push(sphere.pos);
  const sNrm = push(sphere.nrm);
  const sUv = push(sphere.uv);
  const sIdx = push(sphere.idx);
  const lPos = push(led.pos);
  const lNrm = push(led.nrm);
  const lUv = push(led.uv);
  const lIdx = push(led.idx);
  const imgBuf = push(png);

  const gltf = {
    asset: { version: '2.0' },
    scene: 0,
    scenes: [{ nodes: [0, 1, 2] }],
    nodes: [
      { name: 'CarvedArch', mesh: 0 },
      { name: 'CarvedArch_Instance', mesh: 0, translation: [4, 0, 0] },
      { name: 'Main_LED_Wall', mesh: 1 },
    ],
    meshes: [
      {
        name: 'CarvedArch',
        primitives: [{ attributes: { POSITION: 0, NORMAL: 1, TEXCOORD_0: 2 }, indices: 3, material: 0 }],
      },
      {
        name: 'Main_LED_Wall',
        primitives: [{ attributes: { POSITION: 4, NORMAL: 5, TEXCOORD_0: 6 }, indices: 7, material: 0 }],
      },
    ],
    materials: [
      {
        name: 'StageMat',
        pbrMetallicRoughness: {
          baseColorFactor: [1, 1, 1, 1],
          baseColorTexture: { index: 0 },
          roughnessFactor: 0.4,
          metallicFactor: 0.1,
        },
      },
    ],
    textures: [{ source: 0 }],
    images: [{ bufferView: 8, mimeType: 'image/png' }],
    accessors: [
      { bufferView: 0, componentType: 5126, count: sphere.pos.length / 3, type: 'VEC3', min: [-2, 0, -2], max: [2, 3, 2] },
      { bufferView: 1, componentType: 5126, count: sphere.nrm.length / 3, type: 'VEC3' },
      { bufferView: 2, componentType: 5126, count: sphere.uv.length / 2, type: 'VEC2' },
      { bufferView: 3, componentType: 5125, count: sphere.idx.length, type: 'SCALAR' },
      { bufferView: 4, componentType: 5126, count: led.pos.length / 3, type: 'VEC3', min: [-4, 0, 0.02], max: [4, 4, 0.02] },
      { bufferView: 5, componentType: 5126, count: led.nrm.length / 3, type: 'VEC3' },
      { bufferView: 6, componentType: 5126, count: led.uv.length / 2, type: 'VEC2' },
      { bufferView: 7, componentType: 5125, count: led.idx.length, type: 'SCALAR' },
    ],
    bufferViews: [sPos, sNrm, sUv, sIdx, lPos, lNrm, lUv, lIdx, imgBuf].map((r) => ({
      buffer: 0,
      byteOffset: r.offset,
      byteLength: r.byteLength,
    })),
    buffers: [{ byteLength: off }],
  };

  const jsonRaw = Buffer.from(JSON.stringify(gltf), 'utf8');
  const jsonPad = (4 - (jsonRaw.length & 3)) & 3;
  const jsonLen = jsonRaw.length + jsonPad;
  const binLen = off;
  const totalLen = 12 + 8 + jsonLen + 8 + binLen;

  const hdr = Buffer.alloc(20);
  hdr.writeUInt32LE(0x46546c67, 0);
  hdr.writeUInt32LE(2, 4);
  hdr.writeUInt32LE(totalLen, 8);
  hdr.writeUInt32LE(jsonLen, 12);
  hdr.writeUInt32LE(0x4e4f534a, 16);

  const binHdr = Buffer.alloc(8);
  binHdr.writeUInt32LE(binLen, 0);
  binHdr.writeUInt32LE(0x004e4942, 4);

  fs.writeFileSync(
    outPath,
    Buffer.concat([hdr, jsonRaw, Buffer.alloc(jsonPad, 0x20), binHdr, ...chunks])
  );
}

function buildTexturedObjFixture(dir) {
  const sphere = makeDenseSphereBuffers(20, 32); // 1,280 tris
  const png = makePngBytes(128, 128);
  fs.writeFileSync(path.join(dir, 'albedo.png'), png);
  fs.writeFileSync(
    path.join(dir, 'stage.mtl'),
    'newmtl StageObjMat\nKd 0.9 0.9 0.9\nmap_Kd albedo.png\n'
  );
  let obj = 'mtllib stage.mtl\no DenseTrussProp\nusemtl StageObjMat\n';
  for (let i = 0; i < sphere.pos.length; i += 3) {
    obj += `v ${sphere.pos[i].toFixed(5)} ${sphere.pos[i + 1].toFixed(5)} ${sphere.pos[i + 2].toFixed(5)}\n`;
  }
  for (let i = 0; i < sphere.nrm.length; i += 3) {
    obj += `vn ${sphere.nrm[i].toFixed(5)} ${sphere.nrm[i + 1].toFixed(5)} ${sphere.nrm[i + 2].toFixed(5)}\n`;
  }
  for (let i = 0; i < sphere.uv.length; i += 2) {
    obj += `vt ${sphere.uv[i].toFixed(5)} ${sphere.uv[i + 1].toFixed(5)}\n`;
  }
  for (let i = 0; i < sphere.idx.length; i += 3) {
    const a = sphere.idx[i] + 1;
    const b = sphere.idx[i + 1] + 1;
    const c = sphere.idx[i + 2] + 1;
    obj += `f ${a}/${a}/${a} ${b}/${b}/${b} ${c}/${c}/${c}\n`;
  }
  const objPath = path.join(dir, 'stage.obj');
  fs.writeFileSync(objPath, obj);
  return objPath;
}

function parseGlbJson(u8) {
  const dv = new DataView(u8.buffer, u8.byteOffset, u8.byteLength);
  assert.equal(dv.getUint32(0, true), 0x46546c67);
  assert.equal(dv.getUint32(4, true), 2);
  const jsonLen = dv.getUint32(12, true);
  assert.equal(dv.getUint32(16, true), 0x4e4f534a);
  return JSON.parse(new TextDecoder().decode(u8.subarray(20, 20 + jsonLen)).replace(/\0+$/, '').trim());
}

async function bootStudioImporter() {
  const decoderCode = fs.readFileSync(path.join(STUDIO_ROOT, 'js/data/meshopt-decoder.js'), 'utf8');
  const coreCode = fs.readFileSync(path.join(STUDIO_ROOT, 'js/core/01-math-webgl.js'), 'utf8');
  const cryptoCode = fs.readFileSync(path.join(STUDIO_ROOT, 'js/modules/lumi-crypto.js'), 'utf8');
  const decodedBlobs = [];
  const ctx = {
    window: { STUDIO: {} },
    self: {},
    WebAssembly,
    Uint8Array, Int8Array, Uint16Array, Int16Array, Uint32Array, Float32Array,
    DataView, ArrayBuffer, TextDecoder, TextEncoder, Promise, Error, Number, Math, Map, Object, Array, JSON, Set, String, Boolean,
    Blob, Response, CompressionStream, DecompressionStream,
    crypto: webcrypto,
    URL: {
      createObjectURL: (blob) => `blob://mock/${decodedBlobs.push(blob) - 1}`,
      revokeObjectURL: () => {},
    },
    Image: class MockImage {
      set src(url) {
        const idx = Number(url.split('/').pop());
        const blob = decodedBlobs[idx];
        queueMicrotask(async () => {
          const buf = Buffer.from(await blob.arrayBuffer());
          this._bytes = buf;
          this.naturalWidth = 128;
          this.naturalHeight = 64;
          this.width = 128;
          this.height = 64;
          this.onload?.();
        });
      }
    },
  };
  ctx.globalThis = ctx;
  vm.createContext(ctx);
  vm.runInContext(decoderCode, ctx);
  assert.ok(ctx.window.MeshoptDecoder?.supported, 'Real MeshoptDecoder must initialize');
  await ctx.window.MeshoptDecoder.ready;
  vm.runInContext(coreCode.slice(0, coreCode.indexOf('class StageEngine')) + '\nthis.Importer = Importer;', ctx);
  vm.runInContext(cryptoCode, ctx);
  assert.ok(ctx.window.STUDIO.lumiCrypto, 'Real lumiCrypto must initialize');
  return { Importer: ctx.Importer, lumiCrypto: ctx.window.STUDIO.lumiCrypto, decodedBlobs };
}

function buildRiggedCharacterFixtureGlb() {
  const vcount = 128;
  const pos = new Float32Array(vcount * 3);
  const nrm = new Float32Array(vcount * 3);
  const uv = new Float32Array(vcount * 2);
  const joints = new Uint8Array(vcount * 4);
  const weights = new Float32Array(vcount * 4);
  for (let i = 0; i < vcount; i++) {
    pos[i * 3] = (i % 8) * 0.1;
    pos[i * 3 + 1] = Math.floor(i / 8) * 0.1;
    nrm[i * 3 + 2] = 1;
    uv[i * 2] = (i % 8) / 8;
    uv[i * 2 + 1] = Math.floor(i / 8) / 16;
    joints[i * 4] = 0;
    joints[i * 4 + 1] = 1;
    weights[i * 4] = 0.7;
    weights[i * 4 + 1] = 0.3;
  }
  const idx = new Uint16Array(120 * 3);
  for (let t = 0; t < 120; t++) {
    idx[t * 3] = t;
    idx[t * 3 + 1] = (t + 1) % vcount;
    idx[t * 3 + 2] = (t + 2) % vcount;
  }
  const ibm = new Float32Array([
    1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1,
    1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, -0.5, 0, 1,
  ]);
  const animIn = new Float32Array([0, 1]);
  const animOut = new Float32Array([0, 0, 0, 0, 0.2, 0]);
  const png = makePngBytes(128, 128);

  const chunks = [];
  let off = 0;
  const push = (buf) => {
    const u8 = Buffer.from(buf.buffer || buf, buf.byteOffset || 0, buf.byteLength);
    const pad = (4 - (u8.length & 3)) & 3;
    const res = { offset: off, byteLength: u8.length };
    chunks.push(u8);
    if (pad) chunks.push(Buffer.alloc(pad));
    off += u8.length + pad;
    return res;
  };
  const bvs = [pos, nrm, uv, joints, weights, idx, ibm, animIn, animOut, png].map(push);
  const gltf = {
    asset: { version: '2.0' },
    scene: 0,
    scenes: [{ nodes: [0, 1] }],
    nodes: [
      { name: 'DancerBody', mesh: 0, skin: 0 },
      { name: 'RootBone', children: [2] },
      { name: 'SpineBone', translation: [0, 0.5, 0] },
    ],
    skins: [{ joints: [1, 2], inverseBindMatrices: 6 }],
    animations: [{
      name: 'Idle',
      samplers: [{ input: 7, output: 8, interpolation: 'LINEAR' }],
      channels: [{ sampler: 0, target: { node: 2, path: 'translation' } }],
    }],
    meshes: [{
      name: 'DancerMesh',
      primitives: [{
        attributes: { POSITION: 0, NORMAL: 1, TEXCOORD_0: 2, JOINTS_0: 3, WEIGHTS_0: 4 },
        indices: 5,
        material: 0,
      }],
    }],
    materials: [{ name: 'DancerMat', pbrMetallicRoughness: { baseColorTexture: { index: 0 } } }],
    textures: [{ source: 0 }],
    images: [{ bufferView: 9, mimeType: 'image/png' }],
    accessors: [
      { bufferView: 0, componentType: 5126, count: vcount, type: 'VEC3', min: [0, 0, 0], max: [1, 2, 0] },
      { bufferView: 1, componentType: 5126, count: vcount, type: 'VEC3' },
      { bufferView: 2, componentType: 5126, count: vcount, type: 'VEC2' },
      { bufferView: 3, componentType: 5121, count: vcount, type: 'VEC4' },
      { bufferView: 4, componentType: 5126, count: vcount, type: 'VEC4' },
      { bufferView: 5, componentType: 5123, count: idx.length, type: 'SCALAR' },
      { bufferView: 6, componentType: 5126, count: 2, type: 'MAT4' },
      { bufferView: 7, componentType: 5126, count: 2, type: 'SCALAR', min: [0], max: [1] },
      { bufferView: 8, componentType: 5126, count: 2, type: 'VEC3' },
    ],
    bufferViews: bvs.map((r) => ({ buffer: 0, byteOffset: r.offset, byteLength: r.byteLength })),
    buffers: [{ byteLength: off }],
  };
  const jsonRaw = Buffer.from(JSON.stringify(gltf), 'utf8');
  const jsonPad = (4 - (jsonRaw.length & 3)) & 3;
  const jsonLen = jsonRaw.length + jsonPad;
  const totalLen = 12 + 8 + jsonLen + 8 + off;
  const hdr = Buffer.alloc(20);
  hdr.writeUInt32LE(0x46546c67, 0);
  hdr.writeUInt32LE(2, 4);
  hdr.writeUInt32LE(totalLen, 8);
  hdr.writeUInt32LE(jsonLen, 12);
  hdr.writeUInt32LE(0x4e4f534a, 16);
  const binHdr = Buffer.alloc(8);
  binHdr.writeUInt32LE(off, 0);
  binHdr.writeUInt32LE(0x004e4942, 4);
  return Buffer.concat([hdr, jsonRaw, Buffer.alloc(jsonPad, 0x20), binHdr, ...chunks]);
}

function decodeDataUrl(dataUrl) {
  const comma = dataUrl.indexOf(',');
  assert.ok(comma > 0 && dataUrl.slice(0, comma).includes(';base64'));
  return Buffer.from(dataUrl.slice(comma + 1), 'base64');
}

async function main() {
  assert.ok(fs.existsSync(CLI_EXE), `Missing release CLI binary at ${CLI_EXE}`);
  const tmpDir = fs.mkdtempSync(path.join(TOOL_ROOT, '.tmp-roundtrip-'));
  try {
    const glbIn = path.join(tmpDir, 'input.glb');
    const glbOut = path.join(tmpDir, 'input-optimized.glb');
    const glbReOpt = path.join(tmpDir, 'input-reoptimized.glb');
    const glbUniversalOut = path.join(tmpDir, 'input-universal.glb');
    buildTexturedFixtureGlb(glbIn);

    const objIn = buildTexturedObjFixture(tmpDir);
    const objOut = path.join(tmpDir, 'obj-optimized.glb');

    const glbReport = JSON.parse(
      runCli(['optimize', toWinPath(glbIn), '-o', toWinPath(glbOut), '--ratio', '0.4', '--error', '0.04', '--max-tex', '128', '--compat', 'meshopt'])
    );
    assert.ok(glbReport.afterTris < glbReport.beforeTris, 'GLB should reduce triangles');
    assert.equal(glbReport.usedMeshopt, true, 'Meshopt compat mode must emit Meshopt GLB');

    // 2nd-pass re-optimization of already EXT_meshopt_compression + EXT_texture_webp GLB
    const reoptReport = JSON.parse(
      runCli(['optimize', toWinPath(glbOut), '-o', toWinPath(glbReOpt), '--ratio', '0.85', '--error', '0.02', '--max-tex', '128', '--compat', 'meshopt'])
    );
    assert.ok(reoptReport.afterTris > 0 && reoptReport.afterTris <= glbReport.afterTris);

    // Default Auto mode (<= 30 MB) must emit Pure glTF 2.0 compatible with Blender + Web
    const uniReport = JSON.parse(
      runCli(['optimize', toWinPath(glbIn), '-o', toWinPath(glbUniversalOut), '--ratio', '0.4', '--error', '0.04', '--max-tex', '128'])
    );
    assert.equal(uniReport.usedMeshopt, false, 'Auto mode <= 30 MB must emit Pure glTF 2.0');

    const objReport = JSON.parse(
      runCli(['optimize', toWinPath(objIn), '-o', toWinPath(objOut), '--ratio', '0.45', '--error', '0.05', '--max-tex', '64'])
    );
    assert.ok(objReport.afterTris < objReport.beforeTris, 'OBJ should reduce triangles');

    const { Importer, lumiCrypto } = await bootStudioImporter();

    // 1. Verify GLB roundtrip (and 2nd-pass re-optimized GLB) through real Importer.gltf
    for (const [label, candidatePath] of [['1st-pass GLB', glbOut], ['2nd-pass GLB', glbReOpt]]) {
      const glbBytes = fs.readFileSync(candidatePath);
      const glbJson = parseGlbJson(glbBytes);
      assert.ok(glbJson.extensionsRequired.includes('EXT_meshopt_compression'), `${label} missing EXT_meshopt_compression`);
      assert.ok(glbJson.extensionsUsed.includes('EXT_texture_webp'), `${label} missing EXT_texture_webp`);
      assert.equal(glbJson.extensionsUsed.includes('KHR_draco_mesh_compression'), false);
      assert.equal(glbJson.extensionsUsed.includes('KHR_texture_basisu'), false);

      const importedGlb = await Importer.gltf(
        {
          name: path.basename(candidatePath),
          arrayBuffer: async () => glbBytes.buffer.slice(glbBytes.byteOffset, glbBytes.byteOffset + glbBytes.byteLength),
        },
        new Map()
      );
      assert.equal(importedGlb.warnings.length, 0, `${label} warnings: ${importedGlb.warnings.join('; ')}`);
      assert.equal(importedGlb.meshes.length, 3, `${label} must preserve both CarvedArch instances + Main_LED_Wall`);
      assert.ok(importedGlb.meshes[0].p.length / 9 < 2688, `${label} CarvedArch must be simplified`);
      assert.equal(importedGlb.meshes[2].p.length / 9, 32, `${label} Main_LED_Wall must remain auto-locked at 32 tris`);
      const webpBytes = importedGlb.meshes[0].material?.image?._bytes;
      assert.ok(webpBytes, `${label} embedded WebP texture must decode cleanly`);
      assert.equal(webpBytes.subarray(0, 4).toString('ascii'), 'RIFF');
      assert.equal(webpBytes.subarray(8, 12).toString('ascii'), 'WEBP');
    }

    // 1b. Verify Pure glTF 2.0 (Auto/Universal) roundtrip through real Importer.gltf
    {
      const uniBytes = fs.readFileSync(glbUniversalOut);
      const uniJson = parseGlbJson(uniBytes);
      assert.equal((uniJson.extensionsRequired || []).length, 0, 'Pure glTF 2.0 must have no extensionsRequired');
      assert.equal((uniJson.extensionsUsed || []).includes('EXT_meshopt_compression'), false);
      assert.equal((uniJson.extensionsUsed || []).includes('EXT_texture_webp'), false);
      const importedUni = await Importer.gltf(
        {
          name: path.basename(glbUniversalOut),
          arrayBuffer: async () => uniBytes.buffer.slice(uniBytes.byteOffset, uniBytes.byteOffset + uniBytes.byteLength),
        },
        new Map()
      );
      assert.equal(importedUni.warnings.length, 0, `Pure glTF warnings: ${importedUni.warnings.join('; ')}`);
      assert.equal(importedUni.meshes.length, 3);
      assert.equal(importedUni.meshes[2].p.length / 9, 32, 'Pure glTF Main_LED_Wall must remain locked at 32 tris');
    }

    // 2. Verify OBJ->GLB roundtrip through real Importer.gltf
    const objBytes = fs.readFileSync(objOut);
    const importedObj = await Importer.gltf(
      {
        name: 'obj-optimized.glb',
        arrayBuffer: async () => objBytes.buffer.slice(objBytes.byteOffset, objBytes.byteOffset + objBytes.byteLength),
      },
      new Map()
    );
    assert.equal(importedObj.warnings.length, 0);
    assert.equal(importedObj.meshes.length, 1);
    assert.ok(importedObj.meshes[0].p.length / 9 < 1280);
    const objImgBytes = importedObj.meshes[0].material?.image?._bytes;
    assert.ok(objImgBytes && objImgBytes.length > 4, 'OBJ->GLB embedded texture must decode cleanly');
    assert.equal(objImgBytes[0], 0xff, 'Auto mode opaque OBJ texture should encode as standard JPEG');
    assert.equal(objImgBytes[1], 0xd8, 'Auto mode opaque OBJ texture should encode as standard JPEG');

    // 3. Verify real sankhaux.ledstudio roundtrip if present
    const realProjectSrc = path.join(STUDIO_ROOT, 'sankhaux.ledstudio');
    let realProjectOutBytes = 0;
    if (fs.existsSync(realProjectSrc)) {
      const realOut = path.join(tmpDir, 'sankhaux-optimized.ledstudio');
      const realRep = JSON.parse(
        runCli(['optimize', toWinPath(realProjectSrc), '-o', toWinPath(realOut), '--ratio', '0.5', '--error', '0.02'])
      );
      assert.equal(realRep.isLedstudio, true);
      assert.equal(realRep.outputKind, 'ledstudio');
      assert.equal(realRep.charactersOptimized, 0);
      const decOrig = await lumiCrypto.decodeToText(fs.readFileSync(realProjectSrc), { expectedKind: lumiCrypto.KIND_PROJECT });
      const decReal = await lumiCrypto.decodeToText(fs.readFileSync(realOut), { expectedKind: lumiCrypto.KIND_PROJECT });
      const origJson = JSON.parse(decOrig.text);
      const optJson = JSON.parse(decReal.text);
      assert.equal(optJson.screens.length, origJson.screens.length);
      assert.deepEqual(optJson.screens.map((s) => s.name), origJson.screens.map((s) => s.name));
      const embeddedGlb = decodeDataUrl(optJson.model.files[0].data);
      const importedReal = await Importer.gltf(
        {
          name: optJson.model.name,
          arrayBuffer: async () => embeddedGlb.buffer.slice(embeddedGlb.byteOffset, embeddedGlb.byteOffset + embeddedGlb.byteLength),
        },
        new Map()
      );
      assert.equal(importedReal.warnings.length, 0);
      assert.ok(importedReal.meshes.length > 0);
      realProjectOutBytes = fs.statSync(realOut).size;
    }

    // 4. Verify LUMIPAK1 .ledstudio with rigged character (default OFF vs --optimize-characters)
    const riggedCharBytes = buildRiggedCharacterFixtureGlb();
    const synthProject = {
      format: 'ALPHA_LED_STUDIO/0.2',
      schemaVersion: 2,
      appVersion: '15.1.0',
      projectName: 'SynthRoundtrip',
      model: {
        name: 'input.glb',
        demo: false,
        blank: false,
        files: [{
          name: 'input.glb',
          path: 'input.glb',
          data: 'data:model/gltf-binary;base64,' + fs.readFileSync(glbIn).toString('base64'),
        }],
      },
      media: [],
      screens: [{ id: 's1', name: 'Main_LED_Wall', w: 1920, h: 1080, mesh: { name: 'Main_LED_Wall', p: '0', uv: '0' } }],
      master: { width: 3840, height: 1080 },
      lights: [],
      live: {
        customCharacters18: {
          dancer_custom_1: {
            name: 'Dancer 1',
            height: 1.7,
            data: 'data:model/gltf-binary;base64,' + riggedCharBytes.toString('base64'),
          },
        },
      },
    };
    const pakBytes = await lumiCrypto.encodeProtectedText(JSON.stringify(synthProject), {
      kind: lumiCrypto.KIND_PROJECT,
      compress: true,
    });
    const pakInPath = path.join(tmpDir, 'synth-pak.ledstudio');
    const pakOutDefault = path.join(tmpDir, 'synth-pak-default.ledstudio');
    const pakOutChars = path.join(tmpDir, 'synth-pak-chars.ledstudio');
    fs.writeFileSync(pakInPath, pakBytes);

    const pakRepDefault = JSON.parse(
      runCli(['optimize', toWinPath(pakInPath), '-o', toWinPath(pakOutDefault), '--ratio', '0.5'])
    );
    assert.equal(pakRepDefault.charactersOptimized, 0);
    const decDefault = await lumiCrypto.decodeToText(fs.readFileSync(pakOutDefault), { expectedKind: lumiCrypto.KIND_PROJECT });
    assert.equal(decDefault.format, 'lumi-pak');
    const jsonDefault = JSON.parse(decDefault.text);
    assert.equal(
      jsonDefault.live.customCharacters18.dancer_custom_1.data,
      synthProject.live.customCharacters18.dancer_custom_1.data,
      'Default optimize must leave custom characters untouched'
    );
    const pakStageGlb = decodeDataUrl(jsonDefault.model.files[0].data);
    const importedPakStage = await Importer.gltf(
      {
        name: jsonDefault.model.name,
        arrayBuffer: async () => pakStageGlb.buffer.slice(pakStageGlb.byteOffset, pakStageGlb.byteOffset + pakStageGlb.byteLength),
      },
      new Map()
    );
    assert.equal(importedPakStage.warnings.length, 0);
    assert.equal(importedPakStage.meshes.length, 3);
    assert.equal(importedPakStage.meshes[2].p.length / 9, 32, 'LUMIPAK1 repacked stage must preserve Main_LED_Wall at 32 tris');

    const pakRepChars = JSON.parse(
      runCli(['optimize', toWinPath(pakInPath), '-o', toWinPath(pakOutChars), '--ratio', '0.5', '--optimize-characters'])
    );
    assert.equal(pakRepChars.charactersOptimized, 1);
    assert.ok(pakRepChars.characterBytesAfter < pakRepChars.characterBytesBefore);
    const decChars = await lumiCrypto.decodeToText(fs.readFileSync(pakOutChars), { expectedKind: lumiCrypto.KIND_PROJECT });
    const jsonChars = JSON.parse(decChars.text);
    const optCharGlb = decodeDataUrl(jsonChars.live.customCharacters18.dancer_custom_1.data);
    const importedChar = await Importer.gltf(
      {
        name: 'dancer_custom_1.glb',
        arrayBuffer: async () => optCharGlb.buffer.slice(optCharGlb.byteOffset, optCharGlb.byteOffset + optCharGlb.byteLength),
      },
      new Map(),
      { forceSceneAnimMeshes: true }
    );
    assert.equal(importedChar.warnings.length, 0);
    assert.ok(importedChar.meshes.length > 0 && importedChar.meshes.every((m) => Boolean(m._gltfAnim)), 'Optimized rigged character must preserve _gltfAnim');

    // 5. Verify LUMIENC1 (AES-256-GCM) cross-runtime Web Crypto <-> Rust roundtrip
    const encPw = 'AlphaStage#2026';
    const encBytes = await lumiCrypto.encodeProtectedText(JSON.stringify(synthProject), {
      kind: lumiCrypto.KIND_PROJECT,
      compress: true,
      password: encPw,
      iterations: 10000,
    });
    const encInPath = path.join(tmpDir, 'synth-enc.ledstudio');
    const encOutPath = path.join(tmpDir, 'synth-enc-opt.ledstudio');
    fs.writeFileSync(encInPath, encBytes);

    assert.throws(
      () => runCli(['analyze', toWinPath(encInPath)]),
      /PASSWORD_REQUIRED:/,
      'Missing password must fail with PASSWORD_REQUIRED:'
    );
    assert.throws(
      () => runCli(['analyze', toWinPath(encInPath)], { LEDSTUDIO_PASSWORD: 'wrong-password' }),
      /WRONG_PASSWORD:/,
      'Wrong password must fail with WRONG_PASSWORD:'
    );

    const encRep = JSON.parse(
      runCli(
        ['optimize', toWinPath(encInPath), '-o', toWinPath(encOutPath), '--ratio', '0.5'],
        { LEDSTUDIO_PASSWORD: encPw }
      )
    );
    assert.equal(encRep.outputKind, 'ledstudio');
    const decEnc = await lumiCrypto.decodeToText(fs.readFileSync(encOutPath), {
      expectedKind: lumiCrypto.KIND_PROJECT,
      password: encPw,
    });
    assert.equal(decEnc.format, 'lumi-enc');
    assert.equal(decEnc.encrypted, true);
    const jsonEnc = JSON.parse(decEnc.text);
    assert.equal(jsonEnc.screens.length, 1);
    const encStageGlb = decodeDataUrl(jsonEnc.model.files[0].data);
    const importedEncStage = await Importer.gltf(
      {
        name: jsonEnc.model.name,
        arrayBuffer: async () => encStageGlb.buffer.slice(encStageGlb.byteOffset, encStageGlb.byteOffset + encStageGlb.byteLength),
      },
      new Map()
    );
    assert.equal(importedEncStage.warnings.length, 0);
    assert.equal(importedEncStage.meshes.length, 3);
    assert.equal(importedEncStage.meshes[2].p.length / 9, 32, 'LUMIENC1 repacked stage must preserve Main_LED_Wall at 32 tris');

    // 5. Verify Phase 2 --preserve-instances <-> LumiStage Web Phase 1 Importer.gltf({ instancing: true })
    const instIn = path.join(tmpDir, 'inst-input.glb');
    const instOut = path.join(tmpDir, 'inst-output.glb');
    {
      // Build 12 repeated chair nodes sharing 1 mesh + 2 singleton walls sharing 1 material + 1 LED screen
      const grid = makeDenseSphereBuffers(8, 12);
      const wallA = makeDenseSphereBuffers(4, 6);
      const wallB = makeDenseSphereBuffers(4, 6);
      const led = makePlanarLedBuffers();
      const chunks = [];
      let byteOff = 0;
      const bvs = [];
      const accs = [];
      const pushBuf = (arr, compType, type, count, minmax) => {
        const raw = Buffer.from(arr.buffer, arr.byteOffset, arr.byteLength);
        const pad = (4 - (raw.length % 4)) % 4;
        const off = byteOff;
        chunks.push(raw);
        if (pad) chunks.push(Buffer.alloc(pad));
        byteOff += raw.length + pad;
        const bvIdx = bvs.length;
        bvs.push({ buffer: 0, byteOffset: off, byteLength: raw.length });
        const accIdx = accs.length;
        const acc = { bufferView: bvIdx, componentType: compType, count, type };
        if (minmax) { acc.min = minmax.min; acc.max = minmax.max; }
        accs.push(acc);
        return accIdx;
      };
      const addMesh = (name, g, matIdx) => {
        const pArr = g.pos;
        const nArr = g.nrm;
        const uArr = g.uv;
        const iArr = g.idx;
        const min = [Infinity, Infinity, Infinity], max = [-Infinity, -Infinity, -Infinity];
        for (let i = 0; i < pArr.length; i += 3) {
          for (let k = 0; k < 3; k++) {
            if (pArr[i + k] < min[k]) min[k] = pArr[i + k];
            if (pArr[i + k] > max[k]) max[k] = pArr[i + k];
          }
        }
        const pos = pushBuf(pArr, 5126, 'VEC3', pArr.length / 3, { min, max });
        const nrm = pushBuf(nArr, 5126, 'VEC3', nArr.length / 3);
        const uv = pushBuf(uArr, 5126, 'VEC2', uArr.length / 2);
        const idx = pushBuf(iArr, 5125, 'SCALAR', iArr.length);
        return { name, primitives: [{ attributes: { POSITION: pos, NORMAL: nrm, TEXCOORD_0: uv }, indices: idx, material: matIdx }] };
      };
      const meshes = [
        addMesh('ChairProto', grid, 0),
        addMesh('WallA', wallA, 1),
        addMesh('WallB', wallB, 1),
        addMesh('Main_LED_Wall', led, 2),
      ];
      const nodes = [];
      for (let i = 0; i < 12; i++) {
        nodes.push({ name: `Chair_${i}`, mesh: 0, translation: [i * 1.0, 0, 0] });
      }
      for (let i = 0; i < 4; i++) {
        nodes.push({ name: `ChairMir_${i}`, mesh: 0, translation: [i * 1.0, 0, 2], scale: [-1, 1, 1] });
      }
      nodes.push({ name: 'WallNodeA', mesh: 1, translation: [0, 0, 5] });
      nodes.push({ name: 'WallNodeB', mesh: 2, translation: [6, 0, 5] });
      nodes.push({ name: 'Main_LED_Wall', mesh: 3, translation: [0, 2, -5] });
      const gltfJson = {
        asset: { version: '2.0' },
        scene: 0,
        scenes: [{ nodes: nodes.map((_, i) => i) }],
        nodes,
        meshes,
        materials: [
          { name: 'ChairMat', pbrMetallicRoughness: { baseColorFactor: [1, 1, 1, 1] } },
          { name: 'WallMat', pbrMetallicRoughness: { baseColorFactor: [0.5, 0.5, 0.5, 1] } },
          { name: 'LedMat', pbrMetallicRoughness: { baseColorFactor: [0, 0, 0, 1] } },
        ],
        accessors: accs,
        bufferViews: bvs,
        buffers: [{ byteLength: byteOff }],
      };
      let jsonBuf = Buffer.from(JSON.stringify(gltfJson), 'utf8');
      const jPad = (4 - (jsonBuf.length % 4)) % 4;
      if (jPad) jsonBuf = Buffer.concat([jsonBuf, Buffer.alloc(jPad, 0x20)]);
      const binBuf = Buffer.concat(chunks);
      const total = 12 + 8 + jsonBuf.length + 8 + binBuf.length;
      const hdr = Buffer.alloc(12);
      hdr.writeUInt32LE(0x46546c67, 0);
      hdr.writeUInt32LE(2, 4);
      hdr.writeUInt32LE(total, 8);
      const jh = Buffer.alloc(8);
      jh.writeUInt32LE(jsonBuf.length, 0);
      jh.writeUInt32LE(0x4e4f534a, 4);
      const bh = Buffer.alloc(8);
      bh.writeUInt32LE(binBuf.length, 0);
      bh.writeUInt32LE(0x004e4942, 4);
      fs.writeFileSync(instIn, Buffer.concat([hdr, jh, jsonBuf, bh, binBuf]));
    }
    const instRep = JSON.parse(
      runCli(['optimize', toWinPath(instIn), '-o', toWinPath(instOut), '--fit-web'])
    );
    assert.equal(instRep.preservedInstances, true);
    assert.equal(instRep.profileVersion, 4);
    assert.equal(instRep.instancedGroups, 2);
    assert.equal(instRep.totalInstances, 16);
    assert.equal(instRep.drawCalls, 4, 'Expected 4 draw calls (pos + mirrored chair batches + 1 merged wall + 1 LED)');

    const instLegacyOut = path.join(tmpDir, 'inst-legacy-output.glb');
    const instLegacyRep = JSON.parse(
      runCli(['optimize', toWinPath(instIn), '-o', toWinPath(instLegacyOut), '--fit-web', '--no-preserve-instances'])
    );
    assert.equal(instLegacyRep.preservedInstances, false, '--no-preserve-instances must disable instancing');
    assert.equal(instLegacyRep.instancedGroups, 0, '--no-preserve-instances must produce 0 instanced groups');
    const instBytes = fs.readFileSync(instOut);
    const instJl = instBytes.readUInt32LE(12);
    const instJson = JSON.parse(instBytes.subarray(20, 20 + instJl).toString('utf8'));
    assert.equal(instJson.extensionsRequired, undefined, 'Phase 2 instanced GLB should emit Pure glTF 2.0');
    assert.equal(instJson.asset?.extras?.alphaMeshOptimizer?.schema, 2);
    assert.equal(instJson.asset?.extras?.alphaMeshOptimizer?.preserveInstances, true);
    const importedInst = await Importer.gltf(
      {
        name: 'inst-output.glb',
        arrayBuffer: async () => instBytes.buffer.slice(instBytes.byteOffset, instBytes.byteOffset + instBytes.byteLength),
      },
      new Map(),
      { instancing: true, minInstances: 3 }
    );
    assert.equal(importedInst.warnings.length, 0);
    assert.equal(importedInst.meshes.length, 4, 'LumiStage Web Phase 1 Importer.gltf must load into 4 draw calls');
    assert.equal(instRep.instancedGroups, importedInst.instancingStats.instancedBatches, 'instancedGroups must match LumiStage Web');
    assert.equal(instRep.totalInstances, importedInst.instancingStats.totalInstances, 'totalInstances must match LumiStage Web');
    assert.equal(instRep.uniqueTris, importedInst.instancingStats.uniqueTris, 'uniqueTris must match LumiStage Web per-batch GPU count');
    assert.equal(instJson.asset?.extras?.alphaMeshOptimizer?.uniqueTris, importedInst.instancingStats.uniqueTris);
    assert.equal(instJson.asset?.extras?.alphaMeshOptimizer?.renderedTris, importedInst.instancingStats.renderedTris);
    const batchedChair = importedInst.meshes.find((m) => m.isInstanced && !m.instanceMirrored);
    assert.ok(batchedChair, 'LumiStage Web Phase 1 Importer.gltf must produce an isInstanced batch');
    assert.equal(batchedChair.instanceCount, 12);

    console.log('CROSS-RUNTIME ROUNDTRIP OK:', {
      glbBeforeTris: glbReport.beforeTris,
      glbAfterTris: glbReport.afterTris,
      reoptAfterTris: reoptReport.afterTris,
      glbBytesOut: fs.statSync(glbOut).size,
      objBeforeTris: objReport.beforeTris,
      objAfterTris: objReport.afterTris,
      objBytesOut: objBytes.byteLength,
      realProjectOutBytes,
      charBytesBefore: pakRepChars.characterBytesBefore,
      charBytesAfter: pakRepChars.characterBytesAfter,
      instDrawCalls: importedInst.meshes.length,
      instCount: batchedChair.instanceCount,
    });
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
