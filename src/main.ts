import { Channel, invoke } from '@tauri-apps/api/core';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { open, save } from '@tauri-apps/plugin-dialog';
import { formatBytes, Lang, t } from './i18n';

interface Capabilities {
  version: string;
  supportedExtensions: string[];
  cpuThreads: number;
  initialFile: string | null;
}

interface HotspotItem {
  name: string;
  tris: number;
  areaM2: number;
  trisPerM2: number;
}

interface MeshAnalysisItem {
  index: number;
  name: string;
  tris: number;
  vertexCount: number;
  hardLocked: boolean;
  autoLocked: boolean;
  lockReason: string;
  minExtentM: number;
  maxExtentM: number;
}

interface AnalysisReport {
  fileName: string;
  fileBytes: number;
  totalTris: number;
  uniqueTris: number;
  meshCount: number;
  uniqueMeshCount: number;
  textureCount: number;
  maxTexDim: number;
  surfaceAreaM2: number;
  footprintAreaM2: number;
  maxExtentM: number;
  trisPerM2: number;
  meshesPerM2: number;
  scaleAnomaly: string | null;
  heavy: boolean;
  exceedsWebTriCap: boolean;
  hasAnimations: boolean;
  hotspots: HotspotItem[];
  reasons: string[];
  warnings: string[];
  meshes: MeshAnalysisItem[];
}

interface ProgressEvent {
  phase: string;
  done: number;
  total: number;
  message: string;
}

interface OptimizationReport {
  inputPath: string;
  outputPath: string;
  inputBytes: number;
  outputBytes: number;
  byteSavingsPct: number;
  beforeTris: number;
  afterTris: number;
  triSavingsPct: number;
  meshCount: number;
  textureCount: number;
  elapsedMs: number;
  exceedsWebTriCap: boolean;
  warnings: string[];
}

interface UpdateInfo {
  current: string;
  latest: string;
  notes: string;
  available: boolean;
}

function esc(value: unknown): string {
  return String(value ?? '').replace(/[&<>"']/g, (ch) =>
    ({
      '&': '&amp;',
      '<': '&lt;',
      '>': '&gt;',
      '"': '&quot;',
      "'": '&#39;',
    }[ch] ?? ch)
  );
}

const state = {
  lang: 'vi' as Lang,
  caps: null as Capabilities | null,
  inputPath: '',
  analysis: null as AnalysisReport | null,
  lockedMeshes: new Set<number>(),
  meshQuery: '',
  ratioPct: 50,
  targetError: 0.02,
  texMode: '2048' as '2048' | '1024' | 'keep' | 'strip',
  busy: false,
  isDragging: false,
  progressPct: 0,
  progressMsg: '',
  errorMsg: '',
  result: null as OptimizationReport | null,
  update: null as UpdateInfo | null,
  updating: false,
};

async function installUpdate() {
  if (state.busy || state.updating) return;
  state.updating = true;
  state.errorMsg = '';
  render();
  try {
    await invoke('install_update'); // app exits and restarts on success
  } catch (err) {
    state.errorMsg = String(err);
    state.updating = false;
    render();
  }
}

function defaultOutPath(inPath: string): string {
  const clean = inPath.trim();
  const dot = clean.lastIndexOf('.');
  const slash = Math.max(clean.lastIndexOf('/'), clean.lastIndexOf('\\'));
  const stem = dot > slash ? clean.slice(0, dot) : clean;
  return `${stem}-optimized.glb`;
}

async function analyzePath(filePath: string) {
  if (!filePath || state.busy || state.updating) return;
  state.busy = true;
  state.errorMsg = '';
  state.result = null;
  state.progressPct = 15;
  state.progressMsg = t(state.lang, 'Đang đọc và phân tích model 3D...', 'Loading and analyzing 3D model...');
  render();

  try {
    const report = await invoke<AnalysisReport>('analyze_stage', {
      path: filePath,
      memLimitMb: 2048,
    });
    state.inputPath = filePath;
    state.analysis = report;
    state.lockedMeshes = new Set<number>();
    for (const m of report.meshes) {
      if (m.hardLocked || m.autoLocked) {
        state.lockedMeshes.add(m.index);
      }
    }
  } catch (err) {
    state.errorMsg = String(err);
  } finally {
    state.busy = false;
    state.progressPct = 0;
    state.progressMsg = '';
    render();
  }
}

async function browseInputFile() {
  if (state.busy || state.updating) return;
  const selected = await open({
    multiple: false,
    title: t(state.lang, 'Chọn file sân khấu 3D', 'Select 3D Stage File'),
    filters: [
      { name: '3D Stage Models', extensions: ['glb', 'gltf', 'fbx', 'obj'] },
      { name: 'All Files', extensions: ['*'] },
    ],
  });
  if (typeof selected === 'string' && selected.length > 0) {
    await analyzePath(selected);
  }
}

async function runOptimize() {
  if (!state.analysis || !state.inputPath || state.busy || state.updating) return;
  const outPath = await save({
    title: t(state.lang, 'Lưu GLB đã tối ưu', 'Save Optimized GLB'),
    defaultPath: defaultOutPath(state.inputPath),
    filters: [{ name: 'glTF Binary (.glb)', extensions: ['glb'] }],
  });
  if (!outPath) return;

  state.busy = true;
  state.errorMsg = '';
  state.result = null;
  state.progressPct = 5;
  state.progressMsg = t(state.lang, 'Đang khởi chạy pipeline Meshopt...', 'Starting Meshopt pipeline...');
  render();

  const onProgress = new Channel<ProgressEvent>();
  onProgress.onmessage = (ev) => {
    const pct = ev.total > 0 ? Math.min(99, Math.round((ev.done / ev.total) * 100)) : 50;
    if (ev.phase === 'ingest') state.progressPct = 12;
    else if (ev.phase === 'simplify') state.progressPct = 15 + Math.round(pct * 0.45);
    else if (ev.phase === 'textures') state.progressPct = 60 + Math.round(pct * 0.3);
    else if (ev.phase === 'encode_glb') state.progressPct = 92;
    else if (ev.phase === 'done') state.progressPct = 100;
    state.progressMsg = ev.message;
    updateProgressDomOnly();
  };

  try {
    const maxTexSize =
      state.texMode === '2048' ? 2048 : state.texMode === '1024' ? 1024 : 0;
    const stripTextures = state.texMode === 'strip';

    const report = await invoke<OptimizationReport>('optimize_stage', {
      req: {
        inputPath: state.inputPath,
        outputPath: outPath,
        ratio: state.ratioPct / 100,
        targetError: state.targetError,
        maxTexSize,
        webpQuality: 0.80,
        stripTextures,
        lockedMeshes: Array.from(state.lockedMeshes),
        memoryLimitMb: 2048,
      },
      onProgress,
    });
    state.result = report;
  } catch (err) {
    state.errorMsg = String(err);
  } finally {
    state.busy = false;
    state.progressPct = 0;
    state.progressMsg = '';
    render();
  }
}

async function cancelJob() {
  try {
    await invoke<boolean>('cancel_optimization');
    state.progressMsg = t(state.lang, 'Đang hủy tác vụ...', 'Cancelling...');
    updateProgressDomOnly();
  } catch (err) {
    console.warn('cancel_optimization failed:', err);
  }
}

function updateProgressDomOnly() {
  const fill = document.getElementById('progressFill');
  const msg = document.getElementById('progressMsg');
  if (fill) fill.style.width = `${state.progressPct}%`;
  if (msg) msg.textContent = state.progressMsg;
}

function lockReasonLabel(m: MeshAnalysisItem): string {
  if (m.lockReason === 'animated') return t(state.lang, 'Khóa Anim/Skin', 'Locked Anim/Skin');
  if (m.lockReason === 'small') return t(state.lang, 'Khóa <24 tris', 'Locked <24 tris');
  if (m.lockReason === 'led_named_planar') return t(state.lang, 'Khóa LED', 'Locked LED');
  if (m.lockReason === 'planar_panel') return t(state.lang, 'Khóa Phẳng', 'Locked Planar');
  return `${m.tris.toLocaleString()} tris`;
}

function renderMeshRowsHtml(): string {
  if (!state.analysis) return '';
  const q = state.meshQuery.trim().toLowerCase();
  const filtered = state.analysis.meshes.filter(
    (m) => !q || m.name.toLowerCase().includes(q)
  );
  const shown = filtered.slice(0, 300);
  const rows = shown
    .map((m) => {
      const checked = state.lockedMeshes.has(m.index);
      const tagClass = m.hardLocked ? 'is-hard' : checked ? 'is-auto' : '';
      return `<div class="mesh-row">
        <label>
          <input type="checkbox" data-mesh-lock="${m.index}" ${checked ? 'checked' : ''} ${m.hardLocked || state.busy ? 'disabled' : ''}>
          <span class="mesh-name" title="${esc(m.name)}">${esc(m.name)}</span>
        </label>
        <span class="tag ${tagClass}">${esc(lockReasonLabel(m))}</span>
      </div>`;
    })
    .join('');

  const overflow =
    filtered.length > 300
      ? `<div class="dropzone-note">${esc(t(state.lang, `+${filtered.length - 300} mesh nữa (lọc bằng ô tìm kiếm)...`, `+${filtered.length - 300} more meshes (use search filter)...`))}</div>`
      : '';
  return rows + overflow;
}

function render() {
  const app = document.getElementById('app');
  if (!app) return;
  const L = state.lang;
  const a = state.analysis;

  app.innerHTML = `
    <header class="topbar">
      <div class="brand">
        <div class="brand-mark">α</div>
        <div>
          <h1>ALPHA Mesh Optimizer <small style="color:var(--text-tertiary);font-weight:400;">v${esc(state.caps?.version ?? '1.0.0')}</small></h1>
          <p>${esc(t(L, 'Tối ưu sân khấu 3D cỡ lớn (80 MB – 2+ GB) · Xuất GLB Meshopt cho ALPHA LED Studio', 'Optimize large 3D stages (80 MB – 2+ GB) · Export Meshopt GLB for ALPHA LED Studio'))}</p>
        </div>
      </div>
      <div class="topbar-actions">
        ${state.update ? `<button id="updateBtn" type="button" class="btn primary small" title="${esc(state.update.notes)}" ${state.busy || state.updating ? 'disabled' : ''}>${esc(state.updating ? t(L, 'Đang tải bản cập nhật...', 'Downloading update...') : t(L, `Cập nhật v${state.update.latest}`, `Update to v${state.update.latest}`))}</button>` : ''}
        <span class="pill">${esc(t(L, `Xử lý offline · ${state.caps?.cpuThreads ?? '-'} luồng`, `Offline processing · ${state.caps?.cpuThreads ?? '-'} threads`))}</span>
        <button id="langToggle" type="button" class="btn small">${L === 'vi' ? 'EN' : 'VI'}</button>
      </div>
    </header>

    <section id="dropZone" class="dropzone ${state.isDragging ? 'is-drag' : ''}">
      <div class="dropzone-info">
        <strong>${esc(a ? `${a.fileName} (${formatBytes(a.fileBytes)})` : t(L, 'Kéo thả file .glb / .gltf / .fbx / .obj vào đây', 'Drag & drop .glb / .gltf / .fbx / .obj here'))}</strong>
        <span>${esc(state.inputPath || t(L, 'Đọc trực tiếp từ ổ đĩa, không sao chép vào bộ nhớ trình duyệt.', 'Streamed natively from disk without copying into WebView memory.'))}</span>
        <div class="dropzone-note">${esc(t(L, 'File .skp (SketchUp): hãy Export sang .glb hoặc .fbx trước khi tối ưu.', '.skp (SketchUp): please Export to .glb or .fbx before optimizing.'))}</div>
      </div>
      <div>
        <button id="openBtn" type="button" class="btn primary" ${state.busy || state.updating ? 'disabled' : ''}>${esc(t(L, 'Chọn File 3D...', 'Open 3D File...'))}</button>
      </div>
    </section>

    ${state.errorMsg ? `<div class="callout err">${esc(state.errorMsg)}</div>` : ''}

    ${
      state.busy
        ? `<div class="progress-box">
            <div style="display:flex;justify-content:space-between;align-items:center;gap:8px;">
              <span id="progressMsg">${esc(state.progressMsg)}</span>
              <button id="cancelBtn" type="button" class="btn danger small">${esc(t(L, 'Hủy', 'Cancel'))}</button>
            </div>
            <div class="progress-track"><div id="progressFill" class="progress-fill" style="width:${state.progressPct}%"></div></div>
          </div>`
        : ''
    }

    ${
      state.result
        ? `<div class="callout ok">
            <strong>${esc(t(L, 'Xuất GLB tối ưu thành công!', 'Optimized GLB exported successfully!'))}</strong>
            <div>${esc(formatBytes(state.result.inputBytes))} → <b>${esc(formatBytes(state.result.outputBytes))}</b> (${state.result.byteSavingsPct >= 0 ? `-${state.result.byteSavingsPct}%` : `+${Math.abs(state.result.byteSavingsPct)}%`}) · ${state.result.beforeTris.toLocaleString()} → <b>${state.result.afterTris.toLocaleString()}</b> tris (-${state.result.triSavingsPct}%) · ${state.result.elapsedMs} ms</div>
            <div style="margin-top:4px;">${esc(t(L, 'Đầu ra:', 'Output:'))} <code>${esc(state.result.outputPath)}</code> — ${esc(t(L, 'Hãy mở ALPHA Creative LED Studio và Import file .glb này.', 'Import this .glb directly inside ALPHA Creative LED Studio.'))}</div>
            ${state.result.warnings.length ? `<div style="margin-top:4px;color:var(--amber);">${state.result.warnings.map(esc).join('<br>')}</div>` : ''}
          </div>`
        : ''
    }

    ${
      a
        ? `
      <section class="stats-grid">
        <div class="stat-card"><small>${esc(t(L, 'Tổng tam giác (Instances)', 'Total Triangles (Instances)'))}</small><b>${a.totalTris.toLocaleString()}</b></div>
        <div class="stat-card"><small>${esc(t(L, 'Số mesh / node', 'Sub-meshes / Nodes'))}</small><b>${a.uniqueMeshCount} / ${a.meshCount}</b></div>
        <div class="stat-card"><small>${esc(t(L, 'Mật độ bề mặt', 'Surface Density'))}</small><b>${a.trisPerM2 > 0 ? `${a.trisPerM2.toLocaleString()}/m²` : '—'}</b></div>
        <div class="stat-card"><small>${esc(t(L, 'Mesh / m²', 'Meshes / m²'))}</small><b>${a.meshesPerM2 > 0 ? a.meshesPerM2.toFixed(2) : '—'}</b></div>
        <div class="stat-card"><small>${esc(t(L, 'Texture tối đa', 'Max Texture'))}</small><b>${a.textureCount > 0 ? `${a.textureCount} (${a.maxTexDim}px)` : '0'}</b></div>
      </section>

      ${a.exceedsWebTriCap ? `<div class="callout warn">${esc(t(L, 'Model vượt ngưỡng 1.500.000 tam giác của Web Importer. Hãy chọn tỷ lệ giảm sâu hơn (30%–50%) để import mượt trên trình duyệt.', 'Model exceeds ALPHA LED Studio Web Importer 1,500,000-triangle cap. Use a lower ratio (30%–50%) for smooth web import.'))}</div>` : ''}
      ${a.hotspots.length ? `<div class="callout warn">${esc(t(L, 'Điểm nóng polygon: ', 'Polygon hotspots: '))}${a.hotspots.map((h) => `${esc(h.name)} (${h.tris.toLocaleString()} tris, ~${h.trisPerM2.toLocaleString()}/m²)`).join('; ')}</div>` : ''}
      ${a.warnings.length ? `<div class="callout warn">${a.warnings.map(esc).join('<br>')}</div>` : ''}

      <section class="main-grid">
        <div class="panel">
          <div class="panel-head">
            <h2>${esc(t(L, 'Bảo vệ màn LED & Mesh quan trọng', 'Protect LED Screens & Key Meshes'))}</h2>
            <div style="display:flex;gap:6px;">
              <button id="lockAutoBtn" type="button" class="btn small" ${state.busy ? 'disabled' : ''}>${esc(t(L, 'Khóa LED/Phẳng', 'Auto-Lock LED'))}</button>
              <button id="unlockSoftBtn" type="button" class="btn small" ${state.busy ? 'disabled' : ''}>${esc(t(L, 'Mở khóa mềm', 'Unlock Soft'))}</button>
            </div>
          </div>
          <input id="meshSearch" class="search-input" type="search" value="${esc(state.meshQuery)}" placeholder="${esc(t(L, 'Tìm tên mesh...', 'Filter mesh name...'))}" />
          <div id="meshList" class="mesh-list">${renderMeshRowsHtml()}</div>
        </div>

        <div class="panel">
          <div class="panel-head">
            <h2>${esc(t(L, 'Cấu hình tối ưu & Xuất GLB', 'Optimization & GLB Export'))}</h2>
          </div>
          <div class="field-group">
            <label>${esc(t(L, 'Tỷ lệ tam giác giữ lại', 'Target triangle ratio'))}: <b id="ratioValLbl">${state.ratioPct}%</b></label>
            <input id="ratioSlider" class="range-input" type="range" min="10" max="95" step="5" value="${state.ratioPct}" ${state.busy ? 'disabled' : ''} />
            <div class="preset-row">
              ${[30, 50, 70, 85]
                .map(
                  (p) =>
                    `<button type="button" class="btn small ${state.ratioPct === p ? 'active' : ''}" data-ratio-preset="${p}" ${state.busy ? 'disabled' : ''}>${p}%</button>`
                )
                .join('')}
            </div>
          </div>

          <div class="field-group">
            <label for="errSelect">${esc(t(L, 'Ngưỡng sai số hình học (QEM)', 'Geometric error tolerance (QEM)'))}</label>
            <select id="errSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
              <option value="0.01" ${state.targetError === 0.01 ? 'selected' : ''}>${esc(t(L, 'Chặt (0.01) · Giữ chi tiết sắc nét', 'Tight (0.01) · Preserve fine edges'))}</option>
              <option value="0.02" ${state.targetError === 0.02 ? 'selected' : ''}>${esc(t(L, 'Cân bằng (0.02) · Khuyến nghị', 'Balanced (0.02) · Recommended'))}</option>
              <option value="0.05" ${state.targetError === 0.05 ? 'selected' : ''}>${esc(t(L, 'Mạnh (0.05) · Giảm dung lượng tối đa', 'Aggressive (0.05) · Max reduction'))}</option>
            </select>
          </div>

          <div class="field-group">
            <label for="texSelect">${esc(t(L, 'Xử lý Texture (EXT_texture_webp)', 'Texture Policy (EXT_texture_webp)'))}</label>
            <select id="texSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
              <option value="2048" ${state.texMode === '2048' ? 'selected' : ''}>${esc(t(L, 'Nén WebP <= 2048px (Khuyến nghị)', 'Encode WebP <= 2048px (Recommended)'))}</option>
              <option value="1024" ${state.texMode === '1024' ? 'selected' : ''}>${esc(t(L, 'Nén WebP <= 1024px (Siêu nhẹ)', 'Encode WebP <= 1024px (Ultra light)'))}</option>
              <option value="keep" ${state.texMode === 'keep' ? 'selected' : ''}>${esc(t(L, 'Giữ nguyên độ phân giải & định dạng gốc', 'Keep original textures'))}</option>
              <option value="strip" ${state.texMode === 'strip' ? 'selected' : ''}>${esc(t(L, 'Loại bỏ toàn bộ texture', 'Strip all textures'))}</option>
            </select>
          </div>

          <div class="callout">${esc(t(L, 'Đầu ra dùng EXT_meshopt_compression (ATTRIBUTES v0 + TRIANGLES v1), giới hạn 64 MiB/view & 256 MiB/GLB.', 'Output uses EXT_meshopt_compression (ATTRIBUTES v0 + TRIANGLES v1) within 64 MiB/view & 256 MiB/GLB caps.'))}</div>

          <div class="actions-row">
            <button id="optimizeBtn" type="button" class="btn primary" ${state.busy || state.updating ? 'disabled' : ''}>${esc(t(L, 'Tối ưu & Xuất .GLB...', 'Optimize & Export .GLB...'))}</button>
          </div>
        </div>
      </section>
      `
        : ''
    }
  `;

  wireEvents();
}

function wireEvents() {
  document.getElementById('langToggle')?.addEventListener('click', () => {
    state.lang = state.lang === 'vi' ? 'en' : 'vi';
    render();
  });
  document.getElementById('updateBtn')?.addEventListener('click', () => {
    void installUpdate();
  });
  document.getElementById('openBtn')?.addEventListener('click', () => {
    void browseInputFile();
  });
  document.getElementById('cancelBtn')?.addEventListener('click', () => {
    void cancelJob();
  });
  document.getElementById('optimizeBtn')?.addEventListener('click', () => {
    void runOptimize();
  });

  const search = document.getElementById('meshSearch') as HTMLInputElement | null;
  search?.addEventListener('input', () => {
    state.meshQuery = search.value;
    const list = document.getElementById('meshList');
    if (list) {
      list.innerHTML = renderMeshRowsHtml();
      wireMeshCheckboxes();
    }
  });

  document.getElementById('lockAutoBtn')?.addEventListener('click', () => {
    if (!state.analysis) return;
    for (const m of state.analysis.meshes) {
      if (m.hardLocked || m.autoLocked) state.lockedMeshes.add(m.index);
    }
    render();
  });
  document.getElementById('unlockSoftBtn')?.addEventListener('click', () => {
    if (!state.analysis) return;
    const next = new Set<number>();
    for (const m of state.analysis.meshes) {
      if (m.hardLocked) next.add(m.index);
    }
    state.lockedMeshes = next;
    render();
  });

  const slider = document.getElementById('ratioSlider') as HTMLInputElement | null;
  const lbl = document.getElementById('ratioValLbl');
  slider?.addEventListener('input', () => {
    state.ratioPct = Number(slider.value) || 50;
    if (lbl) lbl.textContent = `${state.ratioPct}%`;
  });
  document.querySelectorAll<HTMLButtonElement>('[data-ratio-preset]').forEach((btn) => {
    btn.addEventListener('click', () => {
      state.ratioPct = Number(btn.dataset.ratioPreset) || 50;
      render();
    });
  });

  const errSelect = document.getElementById('errSelect') as HTMLSelectElement | null;
  errSelect?.addEventListener('change', () => {
    state.targetError = Number(errSelect.value) || 0.02;
  });

  const texSelect = document.getElementById('texSelect') as HTMLSelectElement | null;
  texSelect?.addEventListener('change', () => {
    state.texMode = (texSelect.value as typeof state.texMode) || '2048';
  });

  wireMeshCheckboxes();
}

function wireMeshCheckboxes() {
  document.querySelectorAll<HTMLInputElement>('[data-mesh-lock]').forEach((cb) => {
    cb.addEventListener('change', () => {
      const idx = Number(cb.dataset.meshLock);
      if (cb.checked) state.lockedMeshes.add(idx);
      else state.lockedMeshes.delete(idx);
    });
  });
}

async function boot() {
  try {
    state.caps = await invoke<Capabilities>('get_capabilities');
  } catch (err) {
    console.debug('get_capabilities unavailable, using fallback:', err);
    state.caps = {
      version: '1.0.0',
      supportedExtensions: ['.glb', '.gltf', '.fbx', '.obj'],
      cpuThreads: 4,
      initialFile: null,
    };
  }
  render();

  invoke<UpdateInfo>('check_update')
    .then((u) => {
      if (u.available) {
        state.update = u;
        render();
      }
    })
    .catch((err) => console.debug('check_update skipped:', err));

  try {
    await getCurrentWebview().onDragDropEvent((event) => {
      if (event.payload.type === 'enter' || event.payload.type === 'over') {
        if (!state.isDragging) {
          state.isDragging = true;
          document.getElementById('dropZone')?.classList.add('is-drag');
        }
      } else if (event.payload.type === 'leave') {
        state.isDragging = false;
        document.getElementById('dropZone')?.classList.remove('is-drag');
      } else if (event.payload.type === 'drop') {
        state.isDragging = false;
        document.getElementById('dropZone')?.classList.remove('is-drag');
        const first = event.payload.paths?.[0];
        if (first) void analyzePath(first);
      }
    });
  } catch (err) {
    console.debug('Tauri drag-drop listener unavailable (browser preview):', err);
  }

  if (state.caps?.initialFile) {
    await analyzePath(state.caps.initialFile);
  }
}

void boot();
