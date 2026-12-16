import { Channel, invoke } from '@tauri-apps/api/core';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { open, save } from '@tauri-apps/plugin-dialog';
import { formatBytes, Lang, t } from './i18n';
import {
  applyDomTheme,
  bindSystemThemeListeners,
  loadThemePreference,
  resolveSystemTheme,
  saveThemePreference,
  syncNativeWindowTheme,
  ThemePreference,
} from './theme';

interface HwAccelStatus {
  available: boolean;
  encoders: string[];
  vendor: string | null;
}

interface FfmpegStatus {
  ffmpegPath: string | null;
  ffprobePath: string | null;
  version: string | null;
  source: string;
  hasX264: boolean;
  hasOpenh264: boolean;
  hasVp9: boolean;
  hasAac: boolean;
  hasOpus: boolean;
  hwAccel: HwAccelStatus;
}

interface ActiveJobInfo {
  id: string;
  owner: 'gui' | 'bridge';
  kind: string;
  filename: string;
}

interface BridgeStatusSnapshot {
  running: boolean;
  port: number;
  activeJob: ActiveJobInfo | null;
  completedJobs: number;
  protocolSupported: boolean;
  protocolRegistered: boolean;
  ffmpegAvailable: boolean;
}

interface Capabilities {
  version: string;
  supportedExtensions: string[];
  supportedVideoExtensions?: string[];
  cpuThreads: number;
  initialFile: string | null;
  startedByBridgeUrl?: boolean;
}

interface VideoMediaInfo {
  width: number;
  height: number;
  durationSecs: number;
  fps: number;
  bitrateBps: number;
  videoCodec: string | null;
  pixFmt: string | null;
  isHdrOr10bit: boolean;
  hasAudio: boolean;
  audioCodec: string | null;
  containerFormat: string | null;
  rotationDeg: number;
  alphaStamped: boolean;
}

interface VideoAnalysisReport {
  fileName: string;
  fileBytes: number;
  info: VideoMediaInfo;
  avgMbps: number;
  heavy: boolean;
  webHardBlock: boolean;
  reasons: string[];
  recommendedMaxHeight: number;
  recommendedMaxFps: number;
  recommendedCrf: number;
  ffmpeg: FfmpegStatus;
}

interface VideoOptimizationReport {
  inputPath: string;
  outputPath: string;
  inputBytes: number;
  outputBytes: number;
  byteSavingsPct: number;
  beforeWidth: number;
  beforeHeight: number;
  afterWidth: number;
  afterHeight: number;
  durationSecs: number;
  encoderUsed: string;
  hwFallbackUsed: boolean;
  ffmpegSource: string;
  elapsedMs: number;
  warnings: string[];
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
  estTexVramBytes?: number;
  surfaceAreaM2: number;
  footprintAreaM2: number;
  maxExtentM: number;
  trisPerM2: number;
  meshesPerM2: number;
  scaleAnomaly: string | null;
  heavy: boolean;
  exceedsWebTriCap: boolean;
  hasAnimations: boolean;
  recommendedRatioPct: number;
  recommendedTargetError: number;
  recommendedMergeStatic: boolean;
  hotspots: HotspotItem[];
  reasons: string[];
  warnings: string[];
  meshes: MeshAnalysisItem[];
  isLedstudio: boolean;
  ledstudioContainer: string | null;
  embeddedModelName: string | null;
  embeddedModelBytes: number | null;
  projectScreenCount: number;
  customCharacterCount: number;
  customCharacterBytes: number;
  videoCount: number;
  videoBytes: number;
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
  beforeMeshCount: number;
  meshCount: number;
  textureCount: number;
  elapsedMs: number;
  exceedsWebTriCap: boolean;
  postHeavy: boolean;
  postReasons: string[];
  warnings: string[];
  isLedstudio: boolean;
  outputKind: string;
  charactersOptimized: number;
  characterBytesBefore: number;
  characterBytesAfter: number;
  videosOptimized: number;
  videoBytesBefore: number;
  videoBytesAfter: number;
  cropsRescaled: number;
  webReady: boolean;
  webBlockingReasons: string[];
  decodedMeshoptBytes: number;
  passesRun: number;
  usedMeshopt?: boolean;
  preservedInstances?: boolean;
  uniqueTris?: number;
  drawCalls?: number;
  instancedGroups?: number;
  totalInstances?: number;
  instanceVramBytes?: number;
}

interface UpdateInfo {
  current: string;
  latest: string;
  notes: string;
  available: boolean;
  canSelfUpdate?: boolean;
}

const LANG_STORAGE_KEY = 'alpha-mesh-opt:lang';
const BRIDGE_PREF_STORAGE_KEY = 'alpha-mesh-opt:web-bridge-enabled';

function loadBridgePreference(): boolean {
  try {
    return localStorage.getItem(BRIDGE_PREF_STORAGE_KEY) === '1';
  } catch {
    return false;
  }
}

function saveBridgePreference(enabled: boolean): void {
  try {
    localStorage.setItem(BRIDGE_PREF_STORAGE_KEY, enabled ? '1' : '0');
  } catch {
    // Ignore storage restriction.
  }
}

function loadLangPreference(): Lang {
  try {
    const saved = localStorage.getItem(LANG_STORAGE_KEY);
    return saved === 'en' ? 'en' : 'vi';
  } catch {
    return 'vi';
  }
}

function saveLangPreference(lang: Lang): void {
  try {
    localStorage.setItem(LANG_STORAGE_KEY, lang);
  } catch {
    // Ignore storage restriction.
  }
}

const initialTheme = loadThemePreference();
applyDomTheme(
  initialTheme,
  initialTheme === 'system' ? resolveSystemTheme() : initialTheme
);

const initialLang = loadLangPreference();
document.documentElement.lang = initialLang;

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

const ICONS = {
  sun: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2.5M12 19.5V22M4.93 4.93l1.77 1.77M17.3 17.3l1.77 1.77M2 12h2.5M19.5 12H22M4.93 19.07l1.77-1.77M17.3 6.7l1.77-1.77"/></svg>`,
  moon: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20.4 14.5A8.5 8.5 0 0 1 9.5 3.6a8.5 8.5 0 1 0 10.9 10.9Z"/></svg>`,
  monitor: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/></svg>`,
  upload: `<svg class="icon icon-lg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3l7.5 4.25v9.5L12 21l-7.5-4.25v-9.5L12 3Z"/><path d="M12 14V8.5M9.5 10.5L12 8l2.5 2.5"/></svg>`,
  cube: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 2.8L20 7.4v9.2L12 21.2 4 16.6V7.4L12 2.8Z"/><path d="M4 7.4l8 4.6 8-4.6M12 12v9.2"/></svg>`,
  shield: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3l7 3v5.5c0 4.6-2.9 8.4-7 9.5-4.1-1.1-7-4.9-7-9.5V6l7-3Z"/><path d="M9.5 12l1.8 1.8 3.4-3.6"/></svg>`,
  sliders: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 7h16M4 17h16"/><circle cx="9" cy="7" r="2.2" fill="var(--bg-surface)"/><circle cx="15" cy="17" r="2.2" fill="var(--bg-surface)"/></svg>`,
  image: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3.5" y="4.5" width="17" height="15" rx="2"/><circle cx="9" cy="9.5" r="1.4"/><path d="M20.5 15.5l-4.5-4.5-6.5 6.5-2.5-2.5-3.5 3.5"/></svg>`,
  film: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4.5" width="18" height="15" rx="2"/><path d="M7.5 4.5v15M16.5 4.5v15M3 9.5h4.5M3 14.5h4.5M16.5 9.5H21M16.5 14.5H21"/></svg>`,
  search: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="11" cy="11" r="6.5"/><path d="M20 20l-4-4"/></svg>`,
  folderOpen: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3.5 7.5a2 2 0 0 1 2-2H9l2 2h7.5a2 2 0 0 1 2 2v1H3.5v-3Z"/><path d="M3.5 10.5h17l-1.3 7.3a1.8 1.8 0 0 1-1.8 1.5H6.6a1.8 1.8 0 0 1-1.8-1.5l-1.3-7.3Z"/></svg>`,
  exportGlb: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 4v10M8.5 10.5L12 14l3.5-3.5"/><path d="M4.5 15.5v2.5a2 2 0 0 0 2 2h11a2 2 0 0 0 2-2v-2.5"/></svg>`,
  checkCircle: `<svg class="icon callout-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><path d="M8.5 12.2l2.4 2.4 4.8-4.8"/></svg>`,
  warnTriangle: `<svg class="icon callout-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3.8L21 19.5H3L12 3.8Z"/><path d="M12 9.5v4.2M12 16.5h.01"/></svg>`,
  errCircle: `<svg class="icon callout-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><path d="M15 9l-6 6M9 9l6 6"/></svg>`,
  download: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 4v11M8.5 11.5L12 15l3.5-3.5"/><path d="M5 19h14"/></svg>`,
  flagVn: `<svg class="flag-icon" viewBox="0 0 18 12" aria-hidden="true"><rect width="18" height="12" fill="#da251d"/><polygon points="9,2.2 10.05,5.25 13.25,5.25 10.65,7.15 11.65,10.2 9,8.3 6.35,10.2 7.35,7.15 4.75,5.25 7.95,5.25" fill="#ffcd00"/></svg>`,
  flagEn: `<svg class="flag-icon" viewBox="0 0 18 12" aria-hidden="true"><rect width="18" height="12" fill="#012169"/><path d="M0 0L18 12M18 0L0 12" stroke="#fff" stroke-width="2.4"/><path d="M0 0L18 12M18 0L0 12" stroke="#c8102e" stroke-width="1.1"/><path d="M9 0V12M0 6H18" stroke="#fff" stroke-width="3.6"/><path d="M9 0V12M0 6H18" stroke="#c8102e" stroke-width="2"/></svg>`,
};

const state = {
  lang: initialLang as Lang,
  theme: initialTheme as ThemePreference,
  caps: null as Capabilities | null,
  bridge: null as BridgeStatusSnapshot | null,
  bridgeBusy: false,
  ffmpeg: null as FfmpegStatus | null,
  ffmpegChecked: false,
  inputPath: '',
  analysis: null as AnalysisReport | null,
  videoAnalysis: null as VideoAnalysisReport | null,
  lockedMeshes: new Set<number>(),
  meshQuery: '',
  ratioPct: 50,
  targetError: 0.02,
  texMode: '2048' as '2048' | '1024' | 'keep' | 'strip',
  exportCompat: 'auto' as 'auto' | 'universal' | 'meshopt',
  mergeStatic: false,
  preserveInstances: false,
  fitWebBudget: true,
  optimizeCharacters: false,
  optimizeVideos: false,
  optimizeVideosUserTouched: false,
  videoMaxHeight: 1080 as 1080 | 720 | 0,
  videoMaxFps: 30 as 30 | 60 | 0,
  videoCrf: 24 as 22 | 24 | 28,
  videoCodec: 'h264' as 'h264' | 'vp9',
  videoStripAudio: false,
  videoHwAccel: true,
  projectPassword: null as string | null,
  passwordPrompt: null as { path: string; wrongPassword: boolean } | null,
  busy: false,
  isDragging: false,
  progressPct: 0,
  progressMsg: '',
  errorMsg: '',
  result: null as OptimizationReport | null,
  videoResult: null as VideoOptimizationReport | null,
  update: null as UpdateInfo | null,
  updating: false,
  updateDialogOpen: false,
  updateDialogAutoShown: false,
};

function setThemePreference(pref: ThemePreference) {
  state.theme = pref;
  saveThemePreference(pref);
  const resolved = pref === 'system' ? resolveSystemTheme() : pref;
  applyDomTheme(pref, resolved);
  void syncNativeWindowTheme(pref, () => state.theme);

  document.querySelectorAll<HTMLButtonElement>('[data-theme-choice]').forEach((btn) => {
    const active = btn.dataset.themeChoice === pref;
    btn.classList.toggle('is-active', active);
    btn.setAttribute('aria-checked', active ? 'true' : 'false');
    btn.tabIndex = active ? 0 : -1;
  });
}

async function installUpdate() {
  if (state.busy || state.updating) return;
  const selfUpdate = state.update?.canSelfUpdate !== false;
  state.updating = selfUpdate;
  state.errorMsg = '';
  render();
  try {
    await invoke('install_update'); // Windows exits and restarts; macOS opens download page
    if (!selfUpdate) {
      state.updating = false;
      render();
    }
  } catch (err) {
    state.errorMsg = String(err);
    state.updating = false;
    render();
  }
}

function hasFfmpegAvailable(): boolean {
  return Boolean(state.ffmpeg?.ffmpegPath && state.ffmpeg?.ffprobePath);
}

function defaultOutPath(inPath: string, ext: 'glb' | 'ledstudio' | 'mp4' | 'webm' = 'glb'): string {
  const clean = inPath.trim();
  const dot = clean.lastIndexOf('.');
  const slash = Math.max(clean.lastIndexOf('/'), clean.lastIndexOf('\\'));
  const stem = dot > slash ? clean.slice(0, dot) : clean;
  return `${stem}-optimized.${ext}`;
}

function isVideoFilePath(filePath: string): boolean {
  return /\.(mp4|mov|webm|mkv|m4v|avi|ogv|ts|flv|wmv)$/i.test(filePath.trim());
}

function formatDuration(secs: number): string {
  if (!Number.isFinite(secs) || secs <= 0) return '—';
  if (secs < 59.95) return `${secs.toFixed(1)}s`;
  const total = Math.round(secs);
  const m = Math.floor(total / 60);
  const s = total % 60;
  return `${m}:${String(s).padStart(2, '0')}`;
}

async function analyzePath(filePath: string, password?: string | null) {
  if (!filePath || state.busy || state.updating) return;
  const updDlg = getUpdateDialog();
  if (updDlg?.open) updDlg.close();

  if (isVideoFilePath(filePath)) {
    state.busy = true;
    state.errorMsg = '';
    state.result = null;
    state.videoResult = null;
    state.passwordPrompt = null;
    state.progressPct = 20;
    state.progressMsg = t(
      state.lang,
      'Đang đọc metadata video (ffprobe)...',
      'Probing video stream metadata (ffprobe)...'
    );
    render();
    try {
      const report = await invoke<VideoAnalysisReport>('analyze_video', {
        path: filePath,
        ffmpegDir: null,
      });
      state.inputPath = filePath;
      state.analysis = null;
      state.videoAnalysis = report;
      state.videoMaxHeight =
        report.recommendedMaxHeight === 720
          ? 720
          : report.recommendedMaxHeight === 0
            ? 0
            : 1080;
      state.videoMaxFps = report.recommendedMaxFps === 0 ? 0 : 30;
      state.videoCrf = report.recommendedCrf >= 26 ? 28 : 24;
      state.videoCodec = 'h264';
      state.videoStripAudio = false;
      state.videoHwAccel = Boolean(report.ffmpeg?.hwAccel?.available);
      state.ffmpeg = report.ffmpeg;
      state.ffmpegChecked = true;
    } catch (err) {
      state.errorMsg = String(err);
    } finally {
      state.busy = false;
      state.progressPct = 0;
      state.progressMsg = '';
      render();
      maybeAutoShowUpdateDialog();
    }
    return;
  }

  const effectivePassword = password === undefined ? null : password;
  if (state.passwordPrompt && state.passwordPrompt.path !== filePath) {
    state.passwordPrompt = null;
  }
  state.busy = true;
  state.errorMsg = '';
  state.result = null;
  state.videoResult = null;
  state.progressPct = 15;
  state.progressMsg = t(
    state.lang,
    'Đang đọc và phân tích model 3D...',
    'Loading and analyzing 3D model...'
  );
  render();

  try {
    const report = await invoke<AnalysisReport>('analyze_stage', {
      path: filePath,
      memLimitMb: 2048,
      password: effectivePassword,
    });
    state.inputPath = filePath;
    state.analysis = report;
    state.videoAnalysis = null;
    state.passwordPrompt = null;
    state.projectPassword = effectivePassword;
    state.optimizeCharacters = false;
    state.optimizeVideosUserTouched = false;
    state.optimizeVideos = Boolean(
      hasFfmpegAvailable() &&
        report.isLedstudio &&
        report.videoCount > 0 &&
        report.videoBytes > 25 * 1024 * 1024
    );
    state.videoMaxHeight = 1080;
    state.videoMaxFps = 30;
    state.videoCrf = 24;
    state.videoCodec = 'h264';
    state.videoStripAudio = false;
    state.videoHwAccel = Boolean(state.ffmpeg?.hwAccel?.available ?? true);
    state.ratioPct = report.recommendedRatioPct ?? 50;
    state.targetError = report.recommendedTargetError ?? 0.02;
    state.mergeStatic = Boolean(report.recommendedMergeStatic);
    if (report.maxTexDim >= 4096 && state.texMode === 'keep') {
      state.texMode = '2048';
    }
    state.lockedMeshes = new Set<number>();
    for (const m of report.meshes) {
      if (m.hardLocked || m.autoLocked) {
        state.lockedMeshes.add(m.index);
      }
    }
  } catch (err) {
    const msg = String(err);
    if (msg.startsWith('PASSWORD_REQUIRED:') || msg.startsWith('WRONG_PASSWORD:')) {
      state.passwordPrompt = {
        path: filePath,
        wrongPassword: msg.startsWith('WRONG_PASSWORD:'),
      };
      if (!state.analysis || filePath === state.inputPath) {
        state.projectPassword = null;
      }
      state.errorMsg = '';
    } else {
      state.passwordPrompt = null;
      state.errorMsg = msg;
    }
  } finally {
    state.busy = false;
    state.progressPct = 0;
    state.progressMsg = '';
    render();
    if (state.passwordPrompt) {
      document.getElementById('projectPwdInput')?.focus();
    } else {
      maybeAutoShowUpdateDialog();
    }
  }
}

async function browseInputFile() {
  if (state.busy || state.updating) return;
  const selected = await open({
    multiple: false,
    title: t(
      state.lang,
      'Chọn file sân khấu 3D, .ledstudio hoặc Video',
      'Select 3D Stage, .ledstudio, or Video File'
    ),
    filters: [
      {
        name: '3D Stage, LED Studio & Video',
        extensions: [
          'glb',
          'gltf',
          'fbx',
          'obj',
          'ledstudio',
          'mp4',
          'mov',
          'webm',
          'mkv',
          'm4v',
          'avi',
        ],
      },
      {
        name: 'Video (.mp4, .mov, .webm, .mkv)',
        extensions: ['mp4', 'mov', 'webm', 'mkv', 'm4v', 'avi'],
      },
      { name: 'All Files', extensions: ['*'] },
    ],
  });
  if (typeof selected === 'string' && selected.length > 0) {
    await analyzePath(selected);
  }
}

async function runVideoOptimize() {
  if (!state.videoAnalysis || !state.inputPath || state.busy || state.updating) return;
  const outExt = state.videoCodec === 'vp9' ? 'webm' : 'mp4';
  const outPath = await save({
    title: t(state.lang, 'Lưu Video đã tối ưu', 'Save Optimized Video'),
    defaultPath: defaultOutPath(state.inputPath, outExt),
    filters:
      outExt === 'webm'
        ? [{ name: 'WebM VP9 Video (.webm)', extensions: ['webm'] }]
        : [{ name: 'MP4 H.264 Video (.mp4)', extensions: ['mp4'] }],
  });
  if (!outPath) return;
  if (state.busy || state.updating) return;
  const updDlg = getUpdateDialog();
  if (updDlg?.open) updDlg.close();

  state.busy = true;
  state.errorMsg = '';
  state.videoResult = null;
  state.progressPct = 3;
  state.progressMsg = t(
    state.lang,
    'Đang khởi chạy FFmpeg nén video...',
    'Starting FFmpeg video compression...'
  );
  render();

  const onProgress = new Channel<ProgressEvent>();
  onProgress.onmessage = (ev) => {
    const pct = ev.total > 0 ? Math.min(99, Math.round((ev.done / ev.total) * 100)) : 50;
    state.progressPct = ev.phase === 'done' ? 100 : Math.max(3, pct);
    state.progressMsg = ev.message;
    updateProgressDomOnly();
  };

  try {
    const report = await invoke<VideoOptimizationReport>('optimize_video', {
      req: {
        inputPath: state.inputPath,
        outputPath: outPath,
        maxHeight: state.videoMaxHeight,
        maxFps: state.videoMaxFps,
        crf: state.videoCrf,
        codec: state.videoCodec,
        stripAudio: state.videoStripAudio,
        audioKbps: 128,
        hwAccel: state.videoHwAccel,
        ffmpegDir: null,
      },
      onProgress,
    });
    state.videoResult = report;
  } catch (err) {
    state.errorMsg = String(err);
  } finally {
    state.busy = false;
    state.progressPct = 0;
    state.progressMsg = '';
    render();
    maybeAutoShowUpdateDialog();
  }
}

async function runOptimize(mode: 'glb' | 'ledstudio' = 'glb') {
  if (!state.analysis || !state.inputPath || state.busy || state.updating) return;
  const isLedOut = mode === 'ledstudio' && state.analysis.isLedstudio;
  const outExt = isLedOut ? 'ledstudio' : 'glb';
  const outPath = await save({
    title: isLedOut
      ? t(state.lang, 'Lưu dự án .ledstudio đã tối ưu', 'Save Optimized .ledstudio Project')
      : t(state.lang, 'Lưu GLB đã tối ưu', 'Save Optimized GLB'),
    defaultPath: defaultOutPath(state.inputPath, outExt),
    filters: isLedOut
      ? [{ name: 'ALPHA LED Studio (.ledstudio)', extensions: ['ledstudio'] }]
      : [{ name: 'glTF Binary (.glb)', extensions: ['glb'] }],
  });
  if (!outPath) return;
  if (state.busy || state.updating) return;
  const updDlg = getUpdateDialog();
  if (updDlg?.open) updDlg.close();

  state.busy = true;
  state.errorMsg = '';
  state.result = null;
  state.progressPct = 5;
  state.progressMsg = t(
    state.lang,
    'Đang khởi chạy pipeline Meshopt...',
    'Starting Meshopt pipeline...'
  );
  render();

  const onProgress = new Channel<ProgressEvent>();
  onProgress.onmessage = (ev) => {
    const pct = ev.total > 0 ? Math.min(99, Math.round((ev.done / ev.total) * 100)) : 50;
    if (ev.phase === 'unpack_ledstudio') state.progressPct = 8;
    else if (ev.phase === 'ingest') state.progressPct = 14;
    else if (ev.phase === 'simplify') state.progressPct = 18 + Math.round(pct * 0.38);
    else if (ev.phase === 'merge') state.progressPct = 57;
    else if (ev.phase === 'textures') state.progressPct = 60 + Math.round(pct * 0.24);
    else if (ev.phase === 'encode_glb') state.progressPct = 84;
    else if (ev.phase === 'characters') state.progressPct = 86 + Math.round(pct * 0.04);
    else if (ev.phase === 'videos') state.progressPct = 90 + Math.round(pct * 0.06);
    else if (ev.phase === 'pack_ledstudio') state.progressPct = 97;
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
        mergeStaticByMaterial: state.mergeStatic,
        preserveInstances: state.preserveInstances,
        instanceMinCount: 3,
        fitWebBudget: state.fitWebBudget,
        exportCompat: state.exportCompat,
        lockedMeshes: Array.from(state.lockedMeshes),
        memoryLimitMb: 2048,
        password: state.projectPassword,
        optimizeCharacters: Boolean(isLedOut && state.optimizeCharacters),
        optimizeVideos: Boolean(isLedOut && state.optimizeVideos),
        videoConfig:
          isLedOut && state.optimizeVideos
            ? {
                maxHeight: state.videoMaxHeight,
                maxFps: state.videoMaxFps,
                crf: state.videoCrf,
                codec: state.videoCodec,
                stripAudio: state.videoStripAudio,
                audioKbps: 128,
                hwAccel: state.videoHwAccel,
                ffmpegDir: null,
              }
            : null,
      },
      onProgress,
    });
    state.result = report;
  } catch (err) {
    const msg = String(err);
    if (msg.startsWith('PASSWORD_REQUIRED:') || msg.startsWith('WRONG_PASSWORD:')) {
      state.passwordPrompt = {
        path: state.inputPath,
        wrongPassword: msg.startsWith('WRONG_PASSWORD:'),
      };
      state.projectPassword = null;
      state.errorMsg = '';
    } else {
      state.errorMsg = msg;
    }
  } finally {
    state.busy = false;
    state.progressPct = 0;
    state.progressMsg = '';
    render();
    if (state.passwordPrompt) {
      document.getElementById('projectPwdInput')?.focus();
    } else {
      maybeAutoShowUpdateDialog();
    }
  }
}

function getUpdateDialog(): HTMLDialogElement | null {
  return document.getElementById('updateDialog') as HTMLDialogElement | null;
}

function supportsNativeDialog(dialog: HTMLDialogElement | null): dialog is HTMLDialogElement {
  return Boolean(
    dialog &&
      typeof HTMLDialogElement !== 'undefined' &&
      typeof dialog.showModal === 'function'
  );
}

function syncUpdateDialog() {
  const dialog = getUpdateDialog();
  const u = state.update;
  if (!supportsNativeDialog(dialog) || !u) return;
  const L = state.lang;
  const notes = u.notes.trim();
  const selfUpdate = u.canSelfUpdate !== false;

  dialog.dataset.renderedLang = L;
  dialog.dataset.renderedVersion = u.latest;
  dialog.innerHTML = `
    <form method="dialog" class="update-dialog-form">
      <div class="update-dialog-head">
        <div class="update-dialog-icon" aria-hidden="true">${ICONS.download}</div>
        <div class="update-dialog-title-wrap">
          <h1 id="updateDialogTitle" class="update-dialog-title">${esc(
            t(L, 'Đã có phiên bản mới', 'New Version Available')
          )}</h1>
          <div class="update-dialog-versions tabular">
            <span class="version-badge">v${esc(u.current)}</span>
            <span class="update-dialog-arrow" aria-hidden="true">→</span>
            <span class="version-badge is-new">v${esc(u.latest)}</span>
          </div>
        </div>
      </div>
      <p id="updateDialogDesc" class="update-dialog-desc">${esc(
        selfUpdate
          ? t(
              L,
              'Phiên bản mới của ALPHA Mesh Optimizer đã sẵn sàng. Nhấn "Cập nhật ngay" để tự động tải về, kiểm tra toàn vẹn SHA-256 và khởi động lại ứng dụng.',
              'A newer release of ALPHA Mesh Optimizer is ready. Click "Update Now" to download, verify SHA-256 integrity, and restart automatically.'
            )
          : t(
              L,
              'Phiên bản mới của ALPHA Mesh Optimizer đã sẵn sàng. Nhấn "Tải bản mới" để mở trang tải gói macOS Universal.',
              'A newer release of ALPHA Mesh Optimizer is ready. Click "Download Update" to open the macOS Universal download page.'
            )
      )}</p>
      ${
        notes
          ? `<div class="update-dialog-notes" tabindex="0" role="region" aria-label="${esc(
              t(L, 'Ghi chú phát hành', 'Release notes')
            )}">${esc(notes)}</div>`
          : ''
      }
      <div class="update-dialog-actions">
        <button type="submit" value="later" class="btn" autofocus>${esc(t(L, 'Để sau', 'Later'))}</button>
        <button type="submit" value="update" class="btn primary">${ICONS.download}<span>${esc(
          selfUpdate
            ? t(L, 'Cập nhật ngay', 'Update Now')
            : t(L, 'Tải bản mới', 'Download Update')
        )}</span></button>
      </div>
    </form>
  `;
}

function openUpdateDialog() {
  const dialog = getUpdateDialog();
  if (!state.update || state.busy || state.updating) return;
  if (!supportsNativeDialog(dialog)) {
    void installUpdate();
    return;
  }
  state.updateDialogOpen = true;
  syncUpdateDialog();
  if (!dialog.open) {
    dialog.showModal();
  }
}

function maybeAutoShowUpdateDialog() {
  const dialog = getUpdateDialog();
  if (
    !supportsNativeDialog(dialog) ||
    !state.update ||
    state.updateDialogAutoShown ||
    state.busy ||
    state.updating ||
    state.passwordPrompt
  ) {
    return;
  }
  state.updateDialogAutoShown = true;
  openUpdateDialog();
}

function wireUpdateDialog() {
  const dialog = getUpdateDialog();
  if (!supportsNativeDialog(dialog)) return;

  dialog.addEventListener('close', () => {
    const choice = dialog.returnValue;
    dialog.returnValue = '';
    state.updateDialogOpen = false;
    if (choice === 'update') {
      void installUpdate();
    }
  });

  if (!('closedBy' in HTMLDialogElement.prototype)) {
    const isOutside = (ev: PointerEvent): boolean => {
      const r = dialog.getBoundingClientRect();
      return (
        ev.clientX < r.left ||
        ev.clientX > r.right ||
        ev.clientY < r.top ||
        ev.clientY > r.bottom
      );
    };
    let pressedOutside = false;
    dialog.addEventListener('pointerdown', (ev) => {
      pressedOutside = ev.isPrimary && ev.button === 0 && isOutside(ev);
    });
    dialog.addEventListener('pointerup', (ev) => {
      if (pressedOutside && ev.isPrimary && ev.button === 0 && isOutside(ev)) {
        dialog.close();
      }
      pressedOutside = false;
    });
    dialog.addEventListener('pointercancel', () => {
      pressedOutside = false;
    });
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
  const pct = document.getElementById('progressPct');
  if (fill) fill.style.width = `${state.progressPct}%`;
  if (msg) msg.textContent = state.progressMsg;
  if (pct) pct.textContent = `${state.progressPct}%`;
}

function lockReasonLabel(m: MeshAnalysisItem, checked: boolean): string {
  if (m.lockReason === 'animated') return t(state.lang, 'Khóa Anim/Skin', 'Locked Anim/Skin');
  if (m.lockReason === 'small') return t(state.lang, 'Khóa <24 tris', 'Locked <24 tris');
  if (m.lockReason === 'project_led_ref') return t(state.lang, 'Khóa LED dự án', 'Project LED/Ref');
  if (m.lockReason === 'led_named_planar') return t(state.lang, 'Khóa LED', 'Locked LED');
  if (m.lockReason === 'planar_panel') return t(state.lang, 'Khóa Phẳng', 'Locked Planar');
  if (checked) return t(state.lang, 'Khóa thủ công', 'Manual Lock');
  return `${m.tris.toLocaleString()} tris`;
}

function lockTagClass(m: MeshAnalysisItem, checked: boolean): string {
  if (m.hardLocked) return 'is-hard';
  if (!checked) return '';
  return m.autoLocked ? 'is-auto' : 'is-manual';
}

function lockedSummaryText(): string {
  if (!state.analysis) return '0 / 0';
  return t(
    state.lang,
    `${state.lockedMeshes.size}/${state.analysis.meshes.length} khóa`,
    `${state.lockedMeshes.size}/${state.analysis.meshes.length} locked`
  );
}

function renderMeshRowsHtml(): string {
  if (!state.analysis) return '';
  const q = state.meshQuery.trim().toLowerCase();
  const filtered = state.analysis.meshes.filter(
    (m) => !q || m.name.toLowerCase().includes(q)
  );
  if (filtered.length === 0) {
    return `<div class="mesh-empty">${esc(
      t(state.lang, 'Không có mesh nào khớp bộ lọc tìm kiếm.', 'No meshes match your search filter.')
    )}</div>`;
  }
  const shown = filtered.slice(0, 300);
  const rows = shown
    .map((m) => {
      const checked = state.lockedMeshes.has(m.index);
      const tagClass = lockTagClass(m, checked);
      return `<div class="mesh-row">
        <label>
          <input type="checkbox" data-mesh-lock="${m.index}" ${checked ? 'checked' : ''} ${m.hardLocked || state.busy ? 'disabled' : ''}>
          <span class="mesh-name" title="${esc(m.name)}">${esc(m.name)}</span>
        </label>
        <span class="tag tabular ${tagClass}" data-mesh-tag="${m.index}">${esc(lockReasonLabel(m, checked))}</span>
      </div>`;
    })
    .join('');

  const overflow =
    filtered.length > 300
      ? `<div class="dropzone-note" style="padding:4px 2px;">${esc(
          t(
            state.lang,
            `+${filtered.length - 300} mesh nữa (lọc bằng ô tìm kiếm)...`,
            `+${filtered.length - 300} more meshes (use search filter)...`
          )
        )}</div>`
      : '';
  return rows + overflow;
}

function renderThemeSwitcherHtml(L: Lang): string {
  const options: Array<{ id: ThemePreference; label: string; icon: string }> = [
    { id: 'light', label: t(L, 'Sáng', 'Light'), icon: ICONS.sun },
    { id: 'dark', label: t(L, 'Tối', 'Dark'), icon: ICONS.moon },
    { id: 'system', label: t(L, 'Hệ thống', 'System'), icon: ICONS.monitor },
  ];

  return `
    <div class="segmented-control" role="radiogroup" aria-label="${esc(t(L, 'Giao diện sáng / tối', 'Color theme'))}">
      ${options
        .map((opt) => {
          const active = state.theme === opt.id;
          return `<button type="button" role="radio" aria-checked="${active ? 'true' : 'false'}" aria-label="${esc(opt.label)}" tabindex="${active ? '0' : '-1'}" class="seg-btn ${active ? 'is-active' : ''}" data-theme-choice="${opt.id}" title="${esc(opt.label)}">${opt.icon}<span class="seg-label">${esc(opt.label)}</span></button>`;
        })
        .join('')}
    </div>
  `;
}

function renderDropzoneHtml(L: Lang, a: AnalysisReport | null, v: VideoAnalysisReport | null): string {
  if (!a && !v) {
    return `
      <section id="dropZone" class="dropzone is-empty ${state.isDragging ? 'is-drag' : ''}">
        <div class="hero-emblem">${ICONS.upload}</div>
        <div class="hero-copy">
          <h2>${esc(t(L, 'Kéo thả mô hình 3D, dự án .ledstudio hoặc Video vào đây', 'Drop a 3D stage, .ledstudio project, or Video here'))}</h2>
          <p>${esc(t(L, 'Tối ưu 100% offline từ ổ đĩa cục bộ: giảm lưới 3D Meshopt, nén WebP và giảm dung lượng video chuẩn WebGL2.', '100% offline local processing: Meshopt 3D decimation, WebP textures, and WebGL2-ready video compression.'))}</p>
        </div>
        <div class="hero-actions">
          <button id="openBtn" type="button" class="btn primary" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.folderOpen}<span>${esc(t(L, 'Chọn File 3D / Video...', 'Open 3D / Video File...'))}</span></button>
          <div class="format-chips">
            <span class="format-chip">.GLB</span>
            <span class="format-chip">.GLTF</span>
            <span class="format-chip">.FBX</span>
            <span class="format-chip">.OBJ</span>
            <span class="format-chip">.LEDSTUDIO</span>
            <span class="format-chip">.MP4 / .MOV / .WEBM</span>
          </div>
          <div class="dropzone-note">${esc(t(L, 'File .skp (SketchUp): hãy Export sang .glb hoặc .fbx trước khi tối ưu.', '.skp (SketchUp): please Export to .glb or .fbx before optimizing.'))}</div>
        </div>
        <div class="hero-capabilities">
          <div class="cap-item">
            <div class="cap-icon">${ICONS.shield}</div>
            <div>
              <strong>${esc(t(L, 'Bảo vệ bề mặt LED UV', 'LED UV Surface Lock'))}</strong>
              <span>${esc(t(L, 'Tự động khóa panel phẳng, màn LED và mesh có animation.', 'Auto-locks planar LED panels, screen meshes, and skinning.'))}</span>
            </div>
          </div>
          <div class="cap-item">
            <div class="cap-icon">${ICONS.sliders}</div>
            <div>
              <strong>${esc(t(L, 'Nén Meshopt & Texture WebP', 'Meshopt & WebP Pipeline'))}</strong>
              <span>${esc(t(L, 'Giữ chuẩn LumiStage WebGL2 (64 MiB/view) và chuyển texture sang WebP.', 'Outputs EXT_meshopt_compression within 64 MiB/view caps with WebP textures.'))}</span>
            </div>
          </div>
          <div class="cap-item">
            <div class="cap-icon">${ICONS.film}</div>
            <div>
              <strong>${esc(t(L, 'Nén Video Rời & Nhúng .LEDSTUDIO', 'Standalone & .LEDSTUDIO Video'))}</strong>
              <span>${esc(t(L, 'Hạ 4K/60fps về 1080p/720p H.264/VP9 faststart, tự động scale lại crop LED.', 'Downscales 4K/60fps to WebGL2 H.264/VP9 faststart and auto-rescales LED crops.'))}</span>
            </div>
          </div>
        </div>
      </section>
    `;
  }

  if (v) {
    return `
      <section id="dropZone" class="dropzone is-loaded ${state.isDragging ? 'is-drag' : ''}">
        <div class="file-strip-main">
          <div class="file-strip-icon">${ICONS.film}</div>
          <div class="file-strip-meta">
            <div class="file-strip-title">
              <strong title="${esc(v.fileName)}">${esc(v.fileName)}</strong>
              <span class="size-pill tabular">${esc(formatBytes(v.fileBytes))}</span>
              <span class="rec-badge tabular">${esc(`${v.info.width}×${v.info.height} · ${v.info.videoCodec ?? 'video'}`)}</span>
              ${
                v.info.alphaStamped
                  ? `<span class="web-ready-pill">${esc(t(L, 'Đã đóng dấu tối ưu', 'Alpha Stamped'))}</span>`
                  : ''
              }
            </div>
            <div class="file-strip-path mono" title="${esc(state.inputPath)}">${esc(state.inputPath)}</div>
          </div>
        </div>
        <div class="file-strip-actions">
          <span class="drop-hint-inline">${esc(t(L, 'Kéo thả file khác để thay thế', 'Drop another file to replace'))}</span>
          <button id="openBtn" type="button" class="btn" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.folderOpen}<span>${esc(t(L, 'Đổi File...', 'Change File...'))}</span></button>
        </div>
      </section>
    `;
  }

  const stage = a!;
  return `
    <section id="dropZone" class="dropzone is-loaded ${state.isDragging ? 'is-drag' : ''}">
      <div class="file-strip-main">
        <div class="file-strip-icon">${ICONS.cube}</div>
        <div class="file-strip-meta">
          <div class="file-strip-title">
            <strong title="${esc(stage.fileName)}">${esc(stage.fileName)}</strong>
            <span class="size-pill tabular">${esc(formatBytes(stage.fileBytes))}</span>
            ${
              stage.isLedstudio
                ? `<span class="rec-badge tabular">${esc(`LED Studio · ${stage.ledstudioContainer ?? 'plain'} · ${stage.projectScreenCount} LED`)}</span>`
                : ''
            }
          </div>
          ${
            stage.isLedstudio && stage.embeddedModelName
              ? `<div class="file-submeta tabular">${esc(t(L, 'Model nhúng:', 'Embedded model:'))} <b>${esc(stage.embeddedModelName)}</b> (${esc(formatBytes(stage.embeddedModelBytes ?? 0))})${
                  stage.videoCount > 0
                    ? ` · ${esc(t(L, 'Video nhúng:', 'Embedded videos:'))} <b>${stage.videoCount}</b> (${esc(formatBytes(stage.videoBytes))})`
                    : ''
                }</div>`
              : ''
          }
          <div class="file-strip-path mono" title="${esc(state.inputPath)}">${esc(state.inputPath)}</div>
        </div>
      </div>
      <div class="file-strip-actions">
        <span class="drop-hint-inline">${esc(t(L, 'Kéo thả file khác để thay thế', 'Drop another file to replace'))}</span>
        <button id="openBtn" type="button" class="btn" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.folderOpen}<span>${esc(t(L, 'Đổi File...', 'Change File...'))}</span></button>
      </div>
    </section>
  `;
}

function renderVideoWorkspaceHtml(L: Lang, v: VideoAnalysisReport): string {
  const hwList = v.ffmpeg.hwAccel?.encoders ?? [];
  return `
    <section class="stats-bar tabular">
      <div class="stat-cell ${Math.max(v.info.width, v.info.height) > 1920 ? 'is-warn' : ''}">
        <small>${esc(t(L, 'Độ phân giải', 'Resolution'))}</small>
        <b>${v.info.width} × ${v.info.height}</b>
      </div>
      <div class="stat-cell">
        <small>${esc(t(L, 'Thời lượng', 'Duration'))}</small>
        <b>${esc(formatDuration(v.info.durationSecs))}</b>
      </div>
      <div class="stat-cell ${v.info.fps > 31 ? 'is-warn' : ''}">
        <small>${esc(t(L, 'Khung hình (FPS)', 'Frame Rate'))}</small>
        <b>${v.info.fps > 0 ? `${v.info.fps.toFixed(1)} fps` : '—'}</b>
      </div>
      <div class="stat-cell ${v.avgMbps > 10 ? 'is-warn' : ''}">
        <small>${esc(t(L, 'Bitrate TB', 'Avg Bitrate'))}</small>
        <b>${v.avgMbps > 0 ? `${v.avgMbps.toFixed(1)} Mbps` : '—'}</b>
      </div>
      <div class="stat-cell ${v.info.isHdrOr10bit ? 'is-warn' : ''}">
        <small>${esc(t(L, 'Codec / Pixel', 'Codec / Pixel'))}</small>
        <b>${esc(`${v.info.videoCodec ?? '—'} · ${v.info.pixFmt ?? '—'}`)}</b>
      </div>
    </section>

    ${
      v.heavy && v.reasons.length
        ? `<div class="callout warn">${ICONS.warnTriangle}<div class="callout-body"><strong>${esc(
            v.webHardBlock
              ? t(L, 'Video vượt ngưỡng chặn cứng trên ALPHA LED Studio Web:', 'Video exceeds ALPHA LED Studio Web hard-block limit:')
              : t(L, 'Khuyến nghị tối ưu cho ALPHA LED Studio WebGL2:', 'Recommended optimization for ALPHA LED Studio WebGL2:')
          )}</strong> ${v.reasons.map(esc).join(' · ')}</div></div>`
        : `<div class="callout ok">${ICONS.checkCircle}<div class="callout-body"><strong>${esc(t(L, 'Video đã gọn và tương thích tốt với WebGL2.', 'Video is already compact and WebGL2-ready.'))}</strong></div></div>`
    }

    <section class="panel" style="margin-top:12px;">
      <div class="panel-head">
        <div class="panel-title">
          ${ICONS.film}
          <h2>${esc(t(L, 'Cấu hình nén Video chuẩn WebGL2', 'WebGL2 Video Compression Settings'))}</h2>
          <span class="count-badge tabular">${esc(`FFmpeg · ${v.ffmpeg.source}${v.ffmpeg.version ? ` ${v.ffmpeg.version}` : ''}`)}</span>
        </div>
      </div>

      <div class="field-group">
        <label for="vidResSelect">${esc(t(L, 'Giới hạn độ phân giải (không phóng to video nhỏ)', 'Max resolution cap (never upscales)'))}</label>
        <select id="vidResSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
          <option value="1080" ${state.videoMaxHeight === 1080 ? 'selected' : ''}>${esc(t(L, 'Full HD 1080p (<= 1920×1080 · Khuyến nghị LED)', 'Full HD 1080p (<= 1920×1080 · Recommended)'))}</option>
          <option value="720" ${state.videoMaxHeight === 720 ? 'selected' : ''}>${esc(t(L, 'HD 720p (<= 1280×720 · Siêu nhẹ cho Web)', 'HD 720p (<= 1280×720 · Ultra light for Web)'))}</option>
          <option value="0" ${state.videoMaxHeight === 0 ? 'selected' : ''}>${esc(t(L, 'Giữ nguyên độ phân giải gốc', 'Keep original resolution'))}</option>
        </select>
      </div>

      <div class="field-group">
        <label for="vidFpsSelect">${esc(t(L, 'Giới hạn tốc độ khung hình (FPS)', 'Frame rate cap (FPS)'))}</label>
        <select id="vidFpsSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
          <option value="30" ${state.videoMaxFps === 30 ? 'selected' : ''}>${esc(t(L, 'Tối đa 30 fps (Khuyến nghị)', 'Cap at 30 fps (Recommended)'))}</option>
          <option value="60" ${state.videoMaxFps === 60 ? 'selected' : ''}>${esc(t(L, 'Tối đa 60 fps', 'Cap at 60 fps'))}</option>
          <option value="0" ${state.videoMaxFps === 0 ? 'selected' : ''}>${esc(t(L, 'Giữ nguyên FPS gốc', 'Keep original FPS'))}</option>
        </select>
      </div>

      <div class="field-group">
        <label for="vidCrfSelect">${esc(t(L, 'Mức nén / Chất lượng (CRF)', 'Quality / Compression (CRF)'))}</label>
        <select id="vidCrfSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
          <option value="22" ${state.videoCrf === 22 ? 'selected' : ''}>${esc(t(L, 'Cao (CRF 22) · Sắc nét', 'High (CRF 22) · Crisp detail'))}</option>
          <option value="24" ${state.videoCrf === 24 ? 'selected' : ''}>${esc(t(L, 'Cân bằng (CRF 24) · Khuyến nghị', 'Balanced (CRF 24) · Recommended'))}</option>
          <option value="28" ${state.videoCrf === 28 ? 'selected' : ''}>${esc(t(L, 'Nhẹ tối đa (CRF 28) · File nhỏ nhất', 'Compact (CRF 28) · Smallest file'))}</option>
        </select>
      </div>

      <div class="field-group">
        <label for="vidCodecSelect">${esc(t(L, 'Định dạng & Codec đầu ra', 'Output Container & Codec'))}</label>
        <select id="vidCodecSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
          <option value="h264" ${state.videoCodec === 'h264' ? 'selected' : ''}>${esc(t(L, 'MP4 H.264 (yuv420p + faststart · Tương thích mọi trình duyệt)', 'MP4 H.264 (yuv420p + faststart · Universal WebGL2)'))}</option>
          <option value="vp9" ${state.videoCodec === 'vp9' ? 'selected' : ''} ${v.ffmpeg.hasVp9 ? '' : 'disabled'}>${esc(t(L, 'WebM VP9 + Opus (Nhỏ hơn, nén chậm hơn)', 'WebM VP9 + Opus (Smaller, slower encode)'))}</option>
        </select>
      </div>

      <label class="toggle-card" for="vidStripAudioCheck">
        <input id="vidStripAudioCheck" type="checkbox" ${state.videoStripAudio ? 'checked' : ''} ${state.busy ? 'disabled' : ''} />
        <div class="toggle-card-body">
          <div class="toggle-card-head">
            <span>${esc(t(L, 'Tắt âm thanh (-an) cho màn LED không cần tiếng', 'Strip audio tracks (-an) for silent LED screens'))}</span>
          </div>
          <div class="toggle-card-desc">${esc(t(L, 'Tiết kiệm thêm dung lượng và tránh lỗi giải mã audio trên trình duyệt.', 'Saves extra bandwidth and avoids browser audio codec issues.'))}</div>
        </div>
      </label>

      ${
        hwList.length > 0
          ? `<label class="toggle-card" for="vidHwAccelCheck">
              <input id="vidHwAccelCheck" type="checkbox" ${state.videoHwAccel ? 'checked' : ''} ${state.busy ? 'disabled' : ''} />
              <div class="toggle-card-body">
                <div class="toggle-card-head">
                  <span>${esc(t(L, `Tăng tốc phần cứng GPU (${hwList.join(', ')})`, `GPU hardware acceleration (${hwList.join(', ')})`))}</span>
                </div>
                <div class="toggle-card-desc">${esc(t(L, 'Tự động fallback về CPU nếu driver GPU gặp sự cố.', 'Automatically falls back to CPU if GPU driver fails.'))}</div>
              </div>
            </label>`
          : ''
      }

      <div class="spec-note">${esc(t(L, 'Đầu ra tự động đóng dấu alphaVideoOptimizer/1, chuẩn màu 8-bit yuv420p và +faststart để ALPHA LED Studio nạp mượt tức thì.', 'Output is stamped with alphaVideoOptimizer/1, 8-bit yuv420p, and +faststart for instant ALPHA LED Studio WebGL2 import.'))}</div>

      <div class="actions-row">
        <button id="optimizeVideoBtn" type="button" class="btn primary" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.exportGlb}<span>${esc(t(L, 'Tối ưu & Xuất Video...', 'Optimize & Export Video...'))}</span></button>
      </div>
    </section>
  `;
}

function render() {
  const app = document.getElementById('app');
  if (!app) return;
  const L = state.lang;
  const a = state.analysis;
  const v = state.videoAnalysis;

  app.innerHTML = `
    <header class="topbar">
      <div class="brand-mark"><img src="./mesh-optimizer-logo.webp" alt="ALPHA Mesh Optimizer" width="38" height="38" /></div>
      <div class="topbar-main">
        <div class="topbar-row">
          <div class="brand-title-row">
            <h1>ALPHA Mesh Optimizer</h1>
            <span class="version-badge tabular">v${esc(state.caps?.version ?? '1.0.1')}</span>
          </div>
          <div class="topbar-actions">
            ${
              state.update
                ? `<button id="updateBtn" type="button" class="btn primary small" title="${esc(state.update.notes)}" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.download}<span>${esc(
                    state.update.canSelfUpdate === false
                      ? t(L, `Tải bản v${state.update.latest}`, `Download v${state.update.latest}`)
                      : state.updating
                        ? t(L, 'Đang tải bản cập nhật...', 'Downloading update...')
                        : t(L, `Cập nhật v${state.update.latest}`, `Update to v${state.update.latest}`)
                  )}</span></button>`
                : ''
            }
            <button
              id="webBridgeBtn"
              type="button"
              class="btn small bridge-pill tabular${state.bridge?.running ? ' is-on' : ''}"
              ${state.bridgeBusy ? 'disabled' : ''}
              title="${esc(
                state.bridge?.running
                  ? t(
                      L,
                      `Local Web Bridge đang bật trên 127.0.0.1:${state.bridge.port} cho ALPHA LED Studio Web. Bấm để tắt.`,
                      `Local Web Bridge is active on 127.0.0.1:${state.bridge.port} for ALPHA LED Studio Web. Click to stop.`
                    )
                  : t(
                      L,
                      'Bật Local Web Bridge (127.0.0.1:47821) để ALPHA LED Studio Web tự động giảm mesh & nén video.',
                      'Enable Local Web Bridge (127.0.0.1:47821) so ALPHA LED Studio Web can auto-optimize meshes & videos.'
                    )
              )}"
            ><span class="bridge-dot" aria-hidden="true"></span><span>${esc(
              state.bridge?.running
                ? t(L, `Web Bridge :${state.bridge.port}`, `Web Bridge :${state.bridge.port}`)
                : t(L, 'Web Bridge: Tắt', 'Web Bridge: Off')
            )}</span></button>
            <span class="status-pill tabular"><span class="status-dot" aria-hidden="true"></span>${esc(t(L, `Offline · ${state.caps?.cpuThreads ?? '-'} luồng`, `Offline · ${state.caps?.cpuThreads ?? '-'} threads`))}</span>
            ${renderThemeSwitcherHtml(L)}
            <button id="langToggle" type="button" class="btn small lang-btn" title="${esc(t(L, 'Chuyển sang tiếng Anh', 'Switch to Vietnamese'))}">${
              L === 'vi'
                ? `${ICONS.flagEn}<span>EN</span>`
                : `${ICONS.flagVn}<span>VI</span>`
            }</button>
          </div>
        </div>
        <p class="brand-subtitle">${esc(t(L, 'Tối ưu sân khấu 3D cỡ lớn (80 MB – 2+ GB) & Video LED · Xuất GLB Meshopt / .LEDSTUDIO / MP4 WebGL2', 'Optimize large 3D stages (80 MB – 2+ GB) & LED Videos · Export Meshopt GLB / .LEDSTUDIO / WebGL2 MP4'))}</p>
      </div>
    </header>
    ${
      state.bridge?.activeJob?.owner === 'bridge'
        ? `<section class="bridge-activity-bar" role="status" aria-live="polite">
            <span class="bridge-dot is-pulse" aria-hidden="true"></span>
            <span>${esc(
              t(
                L,
                `Web Bridge đang xử lý (${state.bridge.activeJob.kind}): ${state.bridge.activeJob.filename}`,
                `Web Bridge optimizing (${state.bridge.activeJob.kind}): ${state.bridge.activeJob.filename}`
              )
            )}</span>
            <button id="cancelBridgeJobBtn" type="button" class="btn small">${esc(t(L, 'Hủy job Web', 'Cancel Web Job'))}</button>
          </section>`
        : ''
    }

    ${renderDropzoneHtml(L, a, v)}

    ${
      state.passwordPrompt
        ? `<section class="password-card${state.passwordPrompt.wrongPassword ? ' is-error' : ''}" role="region" aria-label="${esc(t(L, 'Mở khóa tệp .ledstudio', 'Unlock .ledstudio file'))}">
            <div>
              <strong>${esc(t(L, 'Tệp .ledstudio được mã hóa AES-256-GCM', 'AES-256-GCM Encrypted .ledstudio Project'))}</strong>
              <div id="projectPwdHint" role="${state.passwordPrompt.wrongPassword ? 'alert' : 'note'}" class="file-submeta${state.passwordPrompt.wrongPassword ? ' pwd-hint-err' : ''}">${
                state.passwordPrompt.wrongPassword ? `${ICONS.errCircle}<span>` : '<span>'
              }${esc(
                state.passwordPrompt.wrongPassword
                  ? t(L, 'Mật khẩu không đúng. Vui lòng thử lại.', 'Incorrect password. Please try again.')
                  : t(L, 'Nhập mật khẩu để giải mã cục bộ và tối ưu dự án.', 'Enter password to decrypt locally and optimize this project.')
              )}</span></div>
            </div>
            <div class="password-card-row">
              <label for="projectPwdInput" class="sr-only">${esc(t(L, 'Mật khẩu mở tệp .ledstudio', '.ledstudio project password'))}</label>
              <input id="projectPwdInput" class="field-select" type="password" autocomplete="current-password" aria-describedby="projectPwdHint" aria-invalid="${state.passwordPrompt.wrongPassword ? 'true' : 'false'}" placeholder="${esc(t(L, 'Nhập mật khẩu mở tệp...', 'Enter project password...'))}" ${state.busy ? 'disabled' : ''} />
              <button id="unlockPwdBtn" type="button" class="btn primary small" ${state.busy ? 'disabled' : ''}>${esc(t(L, 'Mở khóa', 'Unlock'))}</button>
              <button id="cancelPwdBtn" type="button" class="btn small" ${state.busy ? 'disabled' : ''}>${esc(t(L, 'Hủy', 'Cancel'))}</button>
            </div>
          </section>`
        : ''
    }

    ${
      state.errorMsg
        ? `<div class="callout err" role="alert">${ICONS.errCircle}<div class="callout-body">${esc(state.errorMsg)}</div></div>`
        : ''
    }

    ${
      state.busy
        ? `<div class="progress-box">
            <div class="progress-head">
              <span id="progressMsg" class="progress-label">${esc(state.progressMsg)}</span>
              <div class="progress-right">
                <span id="progressPct" class="progress-pct tabular">${state.progressPct}%</span>
                <button id="cancelBtn" type="button" class="btn danger small">${esc(t(L, 'Hủy', 'Cancel'))}</button>
              </div>
            </div>
            <div class="progress-track"><div id="progressFill" class="progress-fill" style="width:${state.progressPct}%"></div></div>
          </div>`
        : ''
    }

    ${
      state.videoResult
        ? `<div class="callout ${state.videoResult.warnings.length ? 'warn' : 'ok'}">
            ${state.videoResult.warnings.length ? ICONS.warnTriangle : ICONS.checkCircle}
            <div class="callout-body">
              <strong>
                ${esc(t(L, 'Xuất Video tối ưu thành công!', 'Optimized Video exported successfully!'))}
                <span class="web-ready-pill">${esc(t(L, 'Đã đóng dấu WebGL2', 'WebGL2 Stamped'))}</span>
              </strong>
              <div class="result-metrics tabular">
                <span>${esc(formatBytes(state.videoResult.inputBytes))} → <b>${esc(formatBytes(state.videoResult.outputBytes))}</b></span>
                <span class="delta-badge">${state.videoResult.byteSavingsPct >= 0 ? `-${state.videoResult.byteSavingsPct}%` : `+${Math.abs(state.videoResult.byteSavingsPct)}%`}</span>
                <span>· ${state.videoResult.beforeWidth}×${state.videoResult.beforeHeight} → <b>${state.videoResult.afterWidth}×${state.videoResult.afterHeight}</b></span>
                <span>· ${esc(state.videoResult.encoderUsed)}</span>
                <span>· ${state.videoResult.elapsedMs.toLocaleString()} ms</span>
              </div>
              <div class="result-path">${esc(t(L, 'Đầu ra:', 'Output:'))} <code>${esc(state.videoResult.outputPath)}</code></div>
              ${
                state.videoResult.warnings.length
                  ? `<div style="margin-top:6px;color:var(--warn-text);">${state.videoResult.warnings.map(esc).join('<br>')}</div>`
                  : ''
              }
            </div>
          </div>`
        : ''
    }

    ${
      state.result
        ? `<div class="callout ${!state.result.webReady || state.result.postHeavy ? 'warn' : 'ok'}">
            ${!state.result.webReady || state.result.postHeavy ? ICONS.warnTriangle : ICONS.checkCircle}
            <div class="callout-body">
              <strong>
                ${esc(
                  state.result.outputKind === 'ledstudio'
                    ? t(L, 'Xuất .LEDSTUDIO tối ưu thành công!', 'Optimized .LEDSTUDIO exported successfully!')
                    : state.result.webReady
                      ? t(L, 'Xuất GLB tối ưu thành công!', 'Optimized GLB exported successfully!')
                      : t(L, 'Đã xuất GLB nhưng vẫn vượt chuẩn mượt Web', 'GLB exported, but still above smooth Web limits')
                )}
                ${
                  state.result.webReady
                    ? `<span class="web-ready-pill">${esc(t(L, 'Đạt chuẩn Web · Nhập 1 lần thành công', 'Web-ready · 1-pass clean import'))}</span>`
                    : ''
                }
              </strong>
              <div class="result-metrics tabular">
                <span>${esc(formatBytes(state.result.inputBytes))} → <b>${esc(formatBytes(state.result.outputBytes))}</b></span>
                <span class="delta-badge">${state.result.byteSavingsPct >= 0 ? `-${state.result.byteSavingsPct}%` : `+${Math.abs(state.result.byteSavingsPct)}%`}</span>
                <span>· ${state.result.beforeTris.toLocaleString()} → <b>${state.result.afterTris.toLocaleString()}</b> tris</span>
                <span class="delta-badge">${state.result.triSavingsPct >= 0 ? `-${state.result.triSavingsPct}%` : `+${Math.abs(state.result.triSavingsPct)}%`}</span>
                <span>· ${state.result.beforeMeshCount.toLocaleString()} → <b>${state.result.meshCount.toLocaleString()}</b> mesh</span>
                ${
                  state.result.charactersOptimized > 0
                    ? `<span>· ${state.result.charactersOptimized} ${esc(t(L, 'nhân vật:', 'character(s):'))} ${esc(formatBytes(state.result.characterBytesBefore))} → <b>${esc(formatBytes(state.result.characterBytesAfter))}</b></span>`
                    : ''
                }
                ${
                  state.result.videosOptimized > 0
                    ? `<span>· ${state.result.videosOptimized} ${esc(t(L, 'video:', 'video(s):'))} ${esc(formatBytes(state.result.videoBytesBefore))} → <b>${esc(formatBytes(state.result.videoBytesAfter))}</b>${state.result.cropsRescaled > 0 ? ` (${state.result.cropsRescaled} crop)` : ''}</span>`
                    : ''
                }
                ${
                  state.result.passesRun > 1
                    ? `<span>· ${state.result.passesRun} ${esc(t(L, 'vòng hội tụ', 'fit passes'))}</span>`
                    : ''
                }
                ${
                  state.result.outputKind !== 'ledstudio'
                    ? `<span>· ${esc(state.result.usedMeshopt ? t(L, 'Meshopt Web', 'Meshopt Web') : t(L, 'glTF 2.0 chuẩn (Blender + Web)', 'Pure glTF 2.0 (Blender + Web)'))}</span>`
                    : ''
                }
                ${
                  state.result.preservedInstances && (state.result.instancedGroups ?? 0) > 0
                    ? `<span>· ${esc(t(L, `GPU Instancing: ${state.result.instancedGroups} nhóm (${(state.result.totalInstances ?? 0).toLocaleString()} bản sao · ${state.result.drawCalls ?? state.result.meshCount} draw calls)`, `GPU Instancing: ${state.result.instancedGroups} groups (${(state.result.totalInstances ?? 0).toLocaleString()} inst · ${state.result.drawCalls ?? state.result.meshCount} draw calls)`))}</span>`
                    : ''
                }
                <span>· ${state.result.elapsedMs.toLocaleString()} ms</span>
              </div>
              <div class="result-path">${esc(t(L, 'Đầu ra:', 'Output:'))} <code>${esc(state.result.outputPath)}</code> — ${esc(
                state.result.outputKind === 'ledstudio'
                  ? t(L, 'Hãy mở file .ledstudio này trong ALPHA Creative LED Studio (đã giữ nguyên LED, đèn, timeline & media).', 'Open this .ledstudio directly in ALPHA Creative LED Studio (LED screens, lights, timeline & media preserved).')
                  : t(L, 'Hãy mở ALPHA Creative LED Studio và Import file .glb này.', 'Import this .glb directly inside ALPHA Creative LED Studio.')
              )}</div>
              ${
                !state.result.webReady && state.result.webBlockingReasons.length
                  ? `<div class="post-warn-box">
                      <strong>${esc(t(L, 'Chưa đạt ngưỡng chuẩn mượt Web (<= 250k tris · <= 250 mesh · <= 30 MB):', 'Above smooth Web target (<= 250k tris · <= 250 meshes · <= 30 MB):'))}</strong>
                      ${state.result.webBlockingReasons.map(esc).join(' · ')}
                      <div style="margin-top:3px;">${esc(t(L, 'File đã được đóng dấu tối ưu để Web ưu tiên nạp trong vùng an toàn. Để mượt tối đa, hãy bật "Đảm bảo chuẩn Web 1 lần" + "Gộp mesh tĩnh" hoặc mở khóa bớt mesh.', 'File is stamped so Web allows import within safe WebGL2 limits. For best FPS, enable "Auto-Fit Web Budget (1-Pass)" + "Merge static meshes" or unlock extra meshes.'))}</div>
                    </div>`
                  : state.result.postHeavy && state.result.postReasons.length
                    ? `<div class="post-warn-box">
                        <strong>${esc(t(L, 'Lưu ý mật độ hiển thị trên Web:', 'Web rendering density note:'))}</strong>
                        ${state.result.postReasons.map(esc).join(' · ')}
                      </div>`
                    : ''
              }
              ${
                state.result.warnings.length
                  ? `<div style="margin-top:6px;color:var(--warn-text);">${state.result.warnings.map(esc).join('<br>')}</div>`
                  : ''
              }
            </div>
          </div>`
        : ''
    }

    ${
      a
        ? `
      <section class="stats-bar tabular">
        <div class="stat-cell ${a.totalTris > 250_000 ? 'is-warn' : ''}">
          <small>${esc(t(L, 'Tổng tam giác (Instances)', 'Total Triangles (Instances)'))}</small>
          <b>${a.totalTris.toLocaleString()}</b>
        </div>
        <div class="stat-cell ${a.meshCount > 250 ? 'is-warn' : ''}">
          <small>${esc(t(L, 'Số mesh / node', 'Sub-meshes / Nodes'))}</small>
          <b>${a.uniqueMeshCount} / ${a.meshCount}</b>
        </div>
        <div class="stat-cell">
          <small>${esc(t(L, 'Mật độ bề mặt', 'Surface Density'))}</small>
          <b>${a.trisPerM2 > 0 ? `${a.trisPerM2.toLocaleString()}/m²` : '—'}</b>
        </div>
        <div class="stat-cell ${a.meshesPerM2 > 1.5 ? 'is-warn' : ''}">
          <small>${esc(t(L, 'Mesh / m²', 'Meshes / m²'))}</small>
          <b>${a.meshesPerM2 > 0 ? a.meshesPerM2.toFixed(2) : '—'}</b>
        </div>
        <div class="stat-cell ${a.maxTexDim >= 4096 ? 'is-warn' : ''}">
          <small>${esc(t(L, 'Texture tối đa', 'Max Texture'))}</small>
          <b>${a.textureCount > 0 ? `${a.textureCount} (${a.maxTexDim}px)` : '0'}</b>
        </div>
      </section>

      ${
        a.heavy && a.reasons.length
          ? `<div class="callout warn">${ICONS.warnTriangle}<div class="callout-body"><strong>${esc(t(L, 'Cảnh báo chuẩn Web ALPHA LED Studio:', 'ALPHA LED Studio Web threshold warning:'))}</strong>${a.reasons.map(esc).join(' · ')}<div style="margin-top:3px;">${esc(t(L, `Đã tự động điền cấu hình khuyến nghị (${a.recommendedRatioPct}% tam giác${a.recommendedTargetError > 0.02 ? ` · QEM ${a.recommendedTargetError}` : ''}${a.recommendedMergeStatic ? ' + Gộp mesh tĩnh' : ''}) để đạt chuẩn Web.`, `Pre-selected recommended settings (${a.recommendedRatioPct}% triangles${a.recommendedTargetError > 0.02 ? ` · QEM ${a.recommendedTargetError}` : ''}${a.recommendedMergeStatic ? ' + Merge static meshes' : ''}) for clean Web import.`))}</div></div></div>`
          : ''
      }
      ${
        a.exceedsWebTriCap
          ? `<div class="callout warn">${ICONS.warnTriangle}<div class="callout-body">${esc(t(L, 'Model vượt ngưỡng 1.500.000 tam giác của Web Importer. Hãy chọn tỷ lệ giảm sâu hơn (30%–50%) để import mượt trên trình duyệt.', 'Model exceeds ALPHA LED Studio Web Importer 1,500,000-triangle cap. Use a lower ratio (30%–50%) for smooth web import.'))}</div></div>`
          : ''
      }
      ${
        a.hotspots.length
          ? `<div class="callout warn">${ICONS.warnTriangle}<div class="callout-body">${esc(t(L, 'Điểm nóng polygon: ', 'Polygon hotspots: '))}${a.hotspots.map((h) => `${esc(h.name)} (${h.tris.toLocaleString()} tris, ~${h.trisPerM2.toLocaleString()}/m²)`).join('; ')}</div></div>`
          : ''
      }
      ${
        a.warnings.length
          ? `<div class="callout warn">${ICONS.warnTriangle}<div class="callout-body">${a.warnings.map(esc).join('<br>')}</div></div>`
          : ''
      }

      <section class="main-grid">
        <div class="panel">
          <div class="panel-head">
            <div class="panel-title">
              ${ICONS.shield}
              <h2>${esc(t(L, 'Bảo vệ màn LED & Mesh', 'LED & Mesh Protection'))}</h2>
              <span id="lockedCountBadge" class="count-badge tabular">${esc(lockedSummaryText())}</span>
            </div>
            <div class="panel-tools">
              <button id="lockAutoBtn" type="button" class="btn small" ${state.busy ? 'disabled' : ''}>${esc(t(L, 'Khóa LED/Phẳng', 'Auto-Lock LED'))}</button>
              <button id="unlockSoftBtn" type="button" class="btn small" ${state.busy ? 'disabled' : ''}>${esc(t(L, 'Mở khóa mềm', 'Unlock Soft'))}</button>
            </div>
          </div>
          <div class="search-wrap">
            ${ICONS.search}
            <input id="meshSearch" class="search-input" type="search" value="${esc(state.meshQuery)}" placeholder="${esc(t(L, 'Tìm tên mesh...', 'Filter mesh name...'))}" />
          </div>
          <div id="meshList" class="mesh-list">${renderMeshRowsHtml()}</div>
        </div>

        <div class="panel">
          <div class="panel-head">
            <div class="panel-title">
              ${ICONS.sliders}
              <h2>${esc(
                a.isLedstudio
                  ? t(L, 'Cấu hình tối ưu & Xuất .LEDSTUDIO', 'Optimization & .LEDSTUDIO Export')
                  : t(L, 'Cấu hình tối ưu & Xuất GLB', 'Optimization & GLB Export')
              )}</h2>
            </div>
          </div>
          <div class="field-group">
            <div class="field-label-row">
              <label for="ratioSlider">${esc(t(L, 'Tỷ lệ tam giác giữ lại', 'Target triangle ratio'))}</label>
              <span id="ratioValLbl" class="ratio-readout tabular">${state.ratioPct}%</span>
            </div>
            <input id="ratioSlider" class="range-input" type="range" min="10" max="95" step="5" value="${state.ratioPct}" ${state.busy ? 'disabled' : ''} />
            <div class="preset-row">
              ${[30, 50, 70, 85]
                .map(
                  (p) =>
                    `<button type="button" class="btn small tabular ${state.ratioPct === p ? 'active' : ''}" data-ratio-preset="${p}" ${state.busy ? 'disabled' : ''}>${p}%</button>`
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
            <label for="compatSelect">${esc(t(L, 'Tương thích đầu ra GLB', 'GLB Export Compatibility'))}</label>
            <select id="compatSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
              <option value="auto" ${state.exportCompat === 'auto' ? 'selected' : ''}>${esc(t(L, 'Tự động — Blender & Web (<= 30 MB chuẩn, > 30 MB nén Meshopt)', 'Auto — Blender & Web (Pure glTF <= 30 MB, Meshopt if > 30 MB)'))}</option>
              <option value="universal" ${state.exportCompat === 'universal' ? 'selected' : ''}>${esc(t(L, 'Phổ thông — Blender / 3D Viewer / Web (glTF 2.0 chuẩn)', 'Universal — Blender / 3D Viewer / Web (Pure glTF 2.0)'))}</option>
              <option value="meshopt" ${state.exportCompat === 'meshopt' ? 'selected' : ''}>${esc(t(L, 'Siêu nén Web — LumiStage (EXT_meshopt_compression + WebP)', 'Web Compact — LumiStage (EXT_meshopt_compression + WebP)'))}</option>
            </select>
          </div>

          <div class="field-group">
            <label for="texSelect">${esc(t(L, 'Xử lý Texture', 'Texture Policy'))}</label>
            <select id="texSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
              <option value="2048" ${state.texMode === '2048' ? 'selected' : ''}>${esc(t(L, 'Nén <= 2048px (Khuyến nghị)', 'Compress <= 2048px (Recommended)'))}</option>
              <option value="1024" ${state.texMode === '1024' ? 'selected' : ''}>${esc(t(L, 'Nén <= 1024px (Siêu nhẹ)', 'Compress <= 1024px (Ultra light)'))}</option>
              <option value="keep" ${state.texMode === 'keep' ? 'selected' : ''}>${esc(t(L, 'Giữ nguyên độ phân giải & định dạng gốc', 'Keep original textures'))}</option>
              <option value="strip" ${state.texMode === 'strip' ? 'selected' : ''}>${esc(t(L, 'Loại bỏ toàn bộ texture', 'Strip all textures'))}</option>
            </select>
          </div>

          <label class="toggle-card" for="fitWebBudgetCheck">
            <input id="fitWebBudgetCheck" type="checkbox" ${state.fitWebBudget ? 'checked' : ''} ${state.busy ? 'disabled' : ''} />
            <div class="toggle-card-body">
              <div class="toggle-card-head">
                <span>${esc(t(L, 'Đảm bảo chuẩn Web trong 1 lần (<= 250k tris · <= 250 mesh · <= 30 MB)', 'Auto-Fit Web Budget in 1 Pass (<= 250k tris · <= 250 meshes · <= 30 MB)'))}</span>
                <span class="rec-badge">${esc(t(L, 'Khuyến nghị', 'Recommended'))}</span>
              </div>
              <div class="toggle-card-desc">${esc(t(L, 'Tự động gộp mesh tĩnh và lặp giảm lưới hội tụ về ngân sách ALPHA LED Studio Web trong 1 lần xuất, vẫn khóa nguyên mặt hiển thị LED.', 'Automatically merges static geometry and iteratively converges within ALPHA LED Studio Web caps in a single pass while keeping LED display faces locked.'))}</div>
            </div>
          </label>

          <label class="toggle-card" for="mergeStaticCheck">
            <input id="mergeStaticCheck" type="checkbox" ${state.mergeStatic ? 'checked' : ''} ${state.busy ? 'disabled' : ''} />
            <div class="toggle-card-body">
              <div class="toggle-card-head">
                <span>${esc(t(L, 'Gộp mesh tĩnh cùng vật liệu (trừ LED/Anim)', 'Merge static meshes by material (keep LED/Anim)'))}</span>
                ${
                  a.recommendedMergeStatic
                    ? `<span class="rec-badge">${esc(t(L, 'Khuyến nghị', 'Recommended'))}</span>`
                    : ''
                }
              </div>
              <div class="toggle-card-desc">${esc(t(L, 'Giảm mạnh số lượng mesh con & draw calls để giữ FPS cao trên Web; màn LED và mesh đã khóa vẫn giữ riêng.', 'Dramatically reduces sub-mesh draw calls for smooth Web FPS while keeping LED screens and locked meshes separate.'))}</div>
            </div>
          </label>

          <label class="toggle-card" for="preserveInstancesCheck">
            <input id="preserveInstancesCheck" type="checkbox" ${state.preserveInstances ? 'checked' : ''} ${state.busy ? 'disabled' : ''} />
            <div class="toggle-card-body">
              <div class="toggle-card-head">
                <span>${esc(t(L, 'Giữ GPU instances (glTF 2.0 chuẩn — LumiStage mới & Blender)', 'Preserve GPU instances (Pure glTF 2.0 — Web Phase 1 & Blender)'))}</span>
              </div>
              <div class="toggle-card-desc">${esc(t(L, 'Giữ các vật thể lặp lại (>= 3 bản sao như ghế/truss) dùng chung 1 mesh mẫu thay vì merge phẳng: file nhỏ 5–10× và giữ chi tiết khung ghế cao hơn (cần LumiStage Web đã hỗ trợ GPU Instancing).', 'Keeps repeated static objects (>= 3 copies such as chairs/trusses) sharing one prototype mesh instead of flat-merging: 5–10x smaller GLB and higher chair detail (requires LumiStage Web with GPU Instancing).'))}</div>
            </div>
          </label>

          ${
            a.isLedstudio && a.customCharacterCount > 0
              ? `<label class="toggle-card" for="optimizeCharsCheck">
                  <input id="optimizeCharsCheck" type="checkbox" ${state.optimizeCharacters ? 'checked' : ''} ${state.busy ? 'disabled' : ''} />
                  <div class="toggle-card-body">
                    <div class="toggle-card-head">
                      <span>${esc(t(L, `Tối ưu nhân vật tùy chỉnh (${a.customCharacterCount} · ${formatBytes(a.customCharacterBytes)})`, `Optimize custom characters (${a.customCharacterCount} · ${formatBytes(a.customCharacterBytes)})`))}</span>
                    </div>
                    <div class="toggle-card-desc">${esc(t(L, 'Nén texture WebP & buffer Meshopt, giữ nguyên 100% khung xương & animation (mặc định tắt).', 'Compresses WebP textures & Meshopt buffers while preserving 100% skeleton rig & animations (off by default).'))}</div>
                  </div>
                </label>`
              : ''
          }

          ${
            a.isLedstudio && a.videoCount > 0
              ? `<label class="toggle-card" for="optimizeVideosCheck">
                  <input id="optimizeVideosCheck" type="checkbox" ${state.optimizeVideos ? 'checked' : ''} ${state.busy || !state.ffmpegChecked || !hasFfmpegAvailable() ? 'disabled' : ''} />
                  <div class="toggle-card-body">
                    <div class="toggle-card-head">
                      <span>${esc(t(L, `Tối ưu video nhúng (${a.videoCount} video · ${formatBytes(a.videoBytes)})`, `Optimize embedded videos (${a.videoCount} video(s) · ${formatBytes(a.videoBytes)})`))}</span>
                      ${a.videoBytes > 25 * 1024 * 1024 && hasFfmpegAvailable() ? `<span class="rec-badge">${esc(t(L, 'Khuyến nghị', 'Recommended'))}</span>` : ''}
                    </div>
                    <div class="toggle-card-desc">${esc(
                      !state.ffmpegChecked
                        ? t(L, 'Đang kiểm tra FFmpeg/FFprobe trên máy...', 'Checking local FFmpeg/FFprobe availability...')
                        : !hasFfmpegAvailable()
                          ? t(L, 'Chưa tìm thấy FFmpeg/FFprobe trên máy hoặc thư mục binaries/. Cài FFmpeg để bật nén video nhúng.', 'FFmpeg/FFprobe not found on PATH or binaries/. Install FFmpeg to enable embedded video compression.')
                          : t(L, 'Nén video trong project.media[] chuẩn WebGL2 H.264/MP4 và tự động scale lại tọa độ crop màn LED.', 'Compresses project.media[] videos to WebGL2 H.264/MP4 and automatically rescales LED screen crop coordinates.')
                    )}</div>
                  </div>
                </label>
                ${
                  state.optimizeVideos
                    ? `<div class="field-group" style="display:grid;grid-template-columns:1fr 1fr;gap:8px;margin-top:6px;">
                        <select id="lsVidResSelect" class="field-select" aria-label="${esc(t(L, 'Giới hạn độ phân giải video nhúng', 'Embedded video max resolution'))}" ${state.busy ? 'disabled' : ''}>
                          <option value="1080" ${state.videoMaxHeight === 1080 ? 'selected' : ''}>${esc(t(L, 'Video <= 1080p (30fps)', 'Video <= 1080p (30fps)'))}</option>
                          <option value="720" ${state.videoMaxHeight === 720 ? 'selected' : ''}>${esc(t(L, 'Video <= 720p (Siêu nhẹ)', 'Video <= 720p (Ultra light)'))}</option>
                        </select>
                        <label class="toggle-card" for="lsVidStripAudioCheck" style="margin:0;padding:6px 10px;">
                          <input id="lsVidStripAudioCheck" type="checkbox" ${state.videoStripAudio ? 'checked' : ''} ${state.busy ? 'disabled' : ''} />
                          <span style="font-size:12px;">${esc(t(L, 'Tắt tiếng (-an)', 'Strip audio (-an)'))}</span>
                        </label>
                      </div>`
                    : ''
                }`
              : ''
          }

          <div class="spec-note">${esc(t(L, 'Đầu ra dùng EXT_meshopt_compression (ATTRIBUTES v0 + TRIANGLES v1), giới hạn 64 MiB/view & 256 MiB/GLB.', 'Output uses EXT_meshopt_compression (ATTRIBUTES v0 + TRIANGLES v1) within 64 MiB/view & 256 MiB/GLB caps.'))}</div>

          <div class="actions-row">
            ${
              a.isLedstudio
                ? `<button id="optimizeBtn" type="button" class="btn primary" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.exportGlb}<span>${esc(t(L, 'Tối ưu & Xuất .LEDSTUDIO...', 'Optimize & Export .LEDSTUDIO...'))}</span></button>
                   <button id="optimizeGlbBtn" type="button" class="btn" ${state.busy || state.updating ? 'disabled' : ''}>${esc(t(L, 'Chỉ xuất .GLB...', 'Export .GLB Only...'))}</button>`
                : `<button id="optimizeBtn" type="button" class="btn primary" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.exportGlb}<span>${esc(t(L, 'Tối ưu & Xuất .GLB...', 'Optimize & Export .GLB...'))}</span></button>`
            }
          </div>
        </div>
      </section>
      `
        : v
          ? renderVideoWorkspaceHtml(L, v)
          : ''
    }
  `;

  wireEvents();
  const updDlg = getUpdateDialog();
  if (
    state.updateDialogOpen &&
    updDlg?.open &&
    (updDlg.dataset.renderedLang !== state.lang ||
      updDlg.dataset.renderedVersion !== state.update?.latest)
  ) {
    syncUpdateDialog();
  }
}

function wireEvents() {
  const themeButtons = Array.from(
    document.querySelectorAll<HTMLButtonElement>('[data-theme-choice]')
  );
  themeButtons.forEach((btn, idx) => {
    btn.addEventListener('click', () => {
      const choice = btn.dataset.themeChoice as ThemePreference | undefined;
      if (choice === 'light' || choice === 'dark' || choice === 'system') {
        setThemePreference(choice);
      }
    });
    btn.addEventListener('keydown', (ev) => {
      let nextIdx = -1;
      if (ev.key === 'ArrowRight' || ev.key === 'ArrowDown') {
        nextIdx = (idx + 1) % themeButtons.length;
      } else if (ev.key === 'ArrowLeft' || ev.key === 'ArrowUp') {
        nextIdx = (idx - 1 + themeButtons.length) % themeButtons.length;
      } else if (ev.key === 'Home') {
        nextIdx = 0;
      } else if (ev.key === 'End') {
        nextIdx = themeButtons.length - 1;
      }
      if (nextIdx >= 0) {
        ev.preventDefault();
        const target = themeButtons[nextIdx];
        const choice = target?.dataset.themeChoice as ThemePreference | undefined;
        if (target && (choice === 'light' || choice === 'dark' || choice === 'system')) {
          setThemePreference(choice);
          target.focus();
        }
      }
    });
  });

  document.getElementById('langToggle')?.addEventListener('click', () => {
    state.lang = state.lang === 'vi' ? 'en' : 'vi';
    saveLangPreference(state.lang);
    document.documentElement.lang = state.lang;
    render();
  });
  document.getElementById('updateBtn')?.addEventListener('click', () => {
    openUpdateDialog();
  });
  document.getElementById('webBridgeBtn')?.addEventListener('click', () => {
    void toggleWebBridge();
  });
  document.getElementById('cancelBridgeJobBtn')?.addEventListener('click', () => {
    void invoke<boolean>('cancel_bridge_job').then(() => refreshBridgeStatus());
  });
  document.getElementById('openBtn')?.addEventListener('click', () => {
    void browseInputFile();
  });
  document.getElementById('cancelBtn')?.addEventListener('click', () => {
    void cancelJob();
  });
  document.getElementById('optimizeBtn')?.addEventListener('click', () => {
    void runOptimize(state.analysis?.isLedstudio ? 'ledstudio' : 'glb');
  });
  document.getElementById('optimizeGlbBtn')?.addEventListener('click', () => {
    void runOptimize('glb');
  });

  const pwdInput = document.getElementById('projectPwdInput') as HTMLInputElement | null;
  const submitPwd = () => {
    if (!state.passwordPrompt || !pwdInput) return;
    const val = pwdInput.value;
    if (!val) {
      pwdInput.focus();
      return;
    }
    void analyzePath(state.passwordPrompt.path, val);
  };
  document.getElementById('unlockPwdBtn')?.addEventListener('click', submitPwd);
  pwdInput?.addEventListener('keydown', (ev) => {
    if (ev.key === 'Enter') {
      ev.preventDefault();
      submitPwd();
    }
  });
  document.getElementById('cancelPwdBtn')?.addEventListener('click', () => {
    state.passwordPrompt = null;
    render();
    document.getElementById('openBtn')?.focus();
    maybeAutoShowUpdateDialog();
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
    document.querySelectorAll<HTMLButtonElement>('[data-ratio-preset]').forEach((btn) => {
      const preset = Number(btn.dataset.ratioPreset);
      btn.classList.toggle('active', preset === state.ratioPct);
    });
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

  const compatSelect = document.getElementById('compatSelect') as HTMLSelectElement | null;
  compatSelect?.addEventListener('change', () => {
    state.exportCompat = (compatSelect.value as typeof state.exportCompat) || 'auto';
  });

  const texSelect = document.getElementById('texSelect') as HTMLSelectElement | null;
  texSelect?.addEventListener('change', () => {
    state.texMode = (texSelect.value as typeof state.texMode) || '2048';
  });

  const fitWebBudgetCheck = document.getElementById('fitWebBudgetCheck') as HTMLInputElement | null;
  fitWebBudgetCheck?.addEventListener('change', () => {
    state.fitWebBudget = fitWebBudgetCheck.checked;
  });

  const mergeStaticCheck = document.getElementById('mergeStaticCheck') as HTMLInputElement | null;
  mergeStaticCheck?.addEventListener('change', () => {
    state.mergeStatic = mergeStaticCheck.checked;
  });

  const preserveInstancesCheck = document.getElementById('preserveInstancesCheck') as HTMLInputElement | null;
  preserveInstancesCheck?.addEventListener('change', () => {
    state.preserveInstances = preserveInstancesCheck.checked;
  });

  const optimizeCharsCheck = document.getElementById('optimizeCharsCheck') as HTMLInputElement | null;
  optimizeCharsCheck?.addEventListener('change', () => {
    state.optimizeCharacters = optimizeCharsCheck.checked;
  });

  const optimizeVideosCheck = document.getElementById('optimizeVideosCheck') as HTMLInputElement | null;
  optimizeVideosCheck?.addEventListener('change', () => {
    state.optimizeVideosUserTouched = true;
    state.optimizeVideos = optimizeVideosCheck.checked;
    render();
    document.getElementById('optimizeVideosCheck')?.focus();
  });

  const lsVidResSelect = document.getElementById('lsVidResSelect') as HTMLSelectElement | null;
  lsVidResSelect?.addEventListener('change', () => {
    state.videoMaxHeight = Number(lsVidResSelect.value) === 720 ? 720 : 1080;
  });

  const lsVidStripAudioCheck = document.getElementById('lsVidStripAudioCheck') as HTMLInputElement | null;
  lsVidStripAudioCheck?.addEventListener('change', () => {
    state.videoStripAudio = lsVidStripAudioCheck.checked;
  });

  document.getElementById('optimizeVideoBtn')?.addEventListener('click', () => {
    void runVideoOptimize();
  });

  const vidResSelect = document.getElementById('vidResSelect') as HTMLSelectElement | null;
  vidResSelect?.addEventListener('change', () => {
    const val = Number(vidResSelect.value);
    state.videoMaxHeight = val === 720 ? 720 : val === 0 ? 0 : 1080;
  });

  const vidFpsSelect = document.getElementById('vidFpsSelect') as HTMLSelectElement | null;
  vidFpsSelect?.addEventListener('change', () => {
    const val = Number(vidFpsSelect.value);
    state.videoMaxFps = val === 60 ? 60 : val === 0 ? 0 : 30;
  });

  const vidCrfSelect = document.getElementById('vidCrfSelect') as HTMLSelectElement | null;
  vidCrfSelect?.addEventListener('change', () => {
    const val = Number(vidCrfSelect.value);
    state.videoCrf = val === 22 ? 22 : val === 28 ? 28 : 24;
  });

  const vidCodecSelect = document.getElementById('vidCodecSelect') as HTMLSelectElement | null;
  vidCodecSelect?.addEventListener('change', () => {
    state.videoCodec = vidCodecSelect.value === 'vp9' ? 'vp9' : 'h264';
  });

  const vidStripAudioCheck = document.getElementById('vidStripAudioCheck') as HTMLInputElement | null;
  vidStripAudioCheck?.addEventListener('change', () => {
    state.videoStripAudio = vidStripAudioCheck.checked;
  });

  const vidHwAccelCheck = document.getElementById('vidHwAccelCheck') as HTMLInputElement | null;
  vidHwAccelCheck?.addEventListener('change', () => {
    state.videoHwAccel = vidHwAccelCheck.checked;
  });

  wireMeshCheckboxes();
}

function wireMeshCheckboxes() {
  const meshByIndex = new Map<number, MeshAnalysisItem>();
  if (state.analysis) {
    for (const m of state.analysis.meshes) {
      meshByIndex.set(m.index, m);
    }
  }

  document.querySelectorAll<HTMLInputElement>('[data-mesh-lock]').forEach((cb) => {
    cb.addEventListener('change', () => {
      const idx = Number(cb.dataset.meshLock);
      if (cb.checked) state.lockedMeshes.add(idx);
      else state.lockedMeshes.delete(idx);

      const mesh = meshByIndex.get(idx);
      const tag = document.querySelector<HTMLElement>(`[data-mesh-tag="${idx}"]`);
      if (mesh && tag) {
        tag.className = `tag tabular ${lockTagClass(mesh, cb.checked)}`;
        tag.textContent = lockReasonLabel(mesh, cb.checked);
      }

      const badge = document.getElementById('lockedCountBadge');
      if (badge) {
        badge.textContent = lockedSummaryText();
      }
    });
  });
}

async function refreshBridgeStatus(silent = true): Promise<void> {
  try {
    const next = await invoke<BridgeStatusSnapshot>('get_bridge_status');
    const changed =
      !state.bridge ||
      state.bridge.running !== next.running ||
      state.bridge.port !== next.port ||
      state.bridge.activeJob?.id !== next.activeJob?.id;
    state.bridge = next;
    if (changed && !state.busy && !state.passwordPrompt) {
      const active = document.activeElement as HTMLInputElement | null;
      if (active?.id !== 'meshSearch') {
        render();
      }
    }
  } catch (err) {
    if (!silent) console.debug('get_bridge_status skipped:', err);
  }
}

async function toggleWebBridge(): Promise<void> {
  if (state.bridgeBusy) return;
  state.bridgeBusy = true;
  render();
  try {
    if (state.bridge?.running) {
      state.bridge = await invoke<BridgeStatusSnapshot>('stop_web_bridge');
      saveBridgePreference(false);
    } else {
      state.bridge = await invoke<BridgeStatusSnapshot>('start_web_bridge', { port: null });
      saveBridgePreference(true);
    }
  } catch (err) {
    state.errorMsg = String(err);
  } finally {
    state.bridgeBusy = false;
    render();
  }
}

async function boot() {
  bindSystemThemeListeners(() => state.theme);
  void syncNativeWindowTheme(state.theme, () => state.theme);
  wireUpdateDialog();

  try {
    state.caps = await invoke<Capabilities>('get_capabilities');
  } catch (err) {
    console.debug('get_capabilities unavailable, using fallback:', err);
    state.caps = {
      version: '1.0.1',
      supportedExtensions: ['.glb', '.gltf', '.fbx', '.obj', '.ledstudio'],
      cpuThreads: 4,
      initialFile: null,
    };
  }
  render();

  const rerenderForFfmpegStatus = () => {
    if (
      !state.analysis?.isLedstudio ||
      state.analysis.videoCount <= 0 ||
      state.busy ||
      state.passwordPrompt
    ) {
      return;
    }
    const active = document.activeElement as HTMLInputElement | null;
    const keepSearch = active?.id === 'meshSearch';
    const selStart = keepSearch ? active.selectionStart : null;
    const selEnd = keepSearch ? active.selectionEnd : null;
    render();
    if (keepSearch) {
      const nextSearch = document.getElementById('meshSearch') as HTMLInputElement | null;
      if (nextSearch) {
        nextSearch.focus();
        if (selStart !== null && selEnd !== null) {
          nextSearch.setSelectionRange(selStart, selEnd);
        }
      }
    }
  };

  // Sync Web Bridge status (auto-start only if user opted in previously or woken via alpha-mesh-opt://serve)
  invoke<BridgeStatusSnapshot>('get_bridge_status')
    .then(async (bs) => {
      state.bridge = bs;
      if (!bs.running && (loadBridgePreference() || state.caps?.startedByBridgeUrl)) {
        try {
          state.bridge = await invoke<BridgeStatusSnapshot>('start_web_bridge', { port: null });
        } catch (err) {
          console.debug('start_web_bridge auto-start skipped:', err);
        }
      }
      render();
    })
    .catch((err) => console.debug('get_bridge_status skipped:', err));
  window.setInterval(() => {
    void refreshBridgeStatus(true);
  }, 1800);

  // Probe FFmpeg & HW encoders asynchronously after first paint so startup UI is instant.
  invoke<FfmpegStatus>('get_ffmpeg_status')
    .then((ff) => {
      state.ffmpeg = ff;
      state.ffmpegChecked = true;
      if (
        state.analysis?.isLedstudio &&
        state.analysis.videoCount > 0 &&
        !state.busy
      ) {
        if (!hasFfmpegAvailable()) {
          state.optimizeVideos = false;
        } else {
          state.videoHwAccel = Boolean(ff.hwAccel?.available);
          if (!state.optimizeVideosUserTouched && state.analysis.videoBytes > 25 * 1024 * 1024) {
            state.optimizeVideos = true;
          }
        }
        rerenderForFfmpegStatus();
      }
    })
    .catch((err) => {
      state.ffmpegChecked = true;
      state.optimizeVideos = false;
      console.debug('get_ffmpeg_status skipped:', err);
      rerenderForFfmpegStatus();
    });

  invoke<UpdateInfo>('check_update')
    .then((u) => {
      if (u.available) {
        state.update = u;
        render();
        maybeAutoShowUpdateDialog();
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
