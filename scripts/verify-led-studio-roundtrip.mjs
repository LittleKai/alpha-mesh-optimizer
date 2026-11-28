import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import zlib from 'node:zlib';

const TOOL_ROOT = path.resolve(new URL('..', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1'));
const STUDIO_ROOT = path.resolve(TOOL_ROOT, '../led-stage-studio');
const CLI_EXE = path.join(TOOL_ROOT, 'target/release/mesh-opt-cli.exe');

function toWinPath(p) {
  if (process.platform === 'linux' && p.startsWith('/mnt/')) {
    const drive = p[5].toUpperCase();
    return `${drive}:${p.slice(6).replace(/\//g, '\\')}`;
  }
  return p;
}

function runCli(args) {
  if (process.platform === 'linux') {
    return execFileSync('win-exec', [toWinPath(CLI_EXE), ...args], { encoding: 'utf8' });
  }
  return execFileSync(CLI_EXE, args, { encoding: 'utf8' });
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
  const decodedBlobs = [];
  const ctx = {
    window: {},
    self: {},
    WebAssembly,
    Uint8Array, Int8Array, Uint16Array, Int16Array, Uint32Array, Float32Array,
    DataView, ArrayBuffer, TextDecoder, Promise, Error, Number, Math, Map, Object, Array, JSON, Set, String, Boolean,
    Blob,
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
  return { Importer: ctx.Importer, decodedBlobs };
}

async function main() {
  assert.ok(fs.existsSync(CLI_EXE), `Missing release CLI binary at ${CLI_EXE}`);
  const tmpDir = fs.mkdtempSync(path.join(TOOL_ROOT, '.tmp-roundtrip-'));
  try {
    const glbIn = path.join(tmpDir, 'input.glb');
    const glbOut = path.join(tmpDir, 'input-optimized.glb');
    const glbReOpt = path.join(tmpDir, 'input-reoptimized.glb');
    buildTexturedFixtureGlb(glbIn);

    const objIn = buildTexturedObjFixture(tmpDir);
    const objOut = path.join(tmpDir, 'obj-optimized.glb');

    const glbReport = JSON.parse(
      runCli(['optimize', toWinPath(glbIn), '-o', toWinPath(glbOut), '--ratio', '0.4', '--error', '0.04', '--max-tex', '128'])
    );
    assert.ok(glbReport.afterTris < glbReport.beforeTris, 'GLB should reduce triangles');

    // 2nd-pass re-optimization of already EXT_meshopt_compression + EXT_texture_webp GLB
    const reoptReport = JSON.parse(
      runCli(['optimize', toWinPath(glbOut), '-o', toWinPath(glbReOpt), '--ratio', '0.85', '--error', '0.02', '--max-tex', '128'])
    );
    assert.ok(reoptReport.afterTris > 0 && reoptReport.afterTris <= glbReport.afterTris);

    const objReport = JSON.parse(
      runCli(['optimize', toWinPath(objIn), '-o', toWinPath(objOut), '--ratio', '0.45', '--error', '0.05', '--max-tex', '64'])
    );
    assert.ok(objReport.afterTris < objReport.beforeTris, 'OBJ should reduce triangles');

    const { Importer } = await bootStudioImporter();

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
    assert.equal(importedObj.meshes[0].material?.image?._bytes.subarray(8, 12).toString('ascii'), 'WEBP');

    console.log('CROSS-RUNTIME ROUNDTRIP OK:', {
      glbBeforeTris: glbReport.beforeTris,
      glbAfterTris: glbReport.afterTris,
      reoptAfterTris: reoptReport.afterTris,
      glbBytesOut: fs.statSync(glbOut).size,
      objBeforeTris: objReport.beforeTris,
      objAfterTris: objReport.afterTris,
      objBytesOut: objBytes.byteLength,
    });
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
