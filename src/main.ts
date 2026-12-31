import { Channel, invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { open, save } from '@tauri-apps/plugin-dialog';
import changelogRaw from '../CHANGELOG.md?raw';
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
import {
  closeOnboardingTour,
  hasSeenTour,
  isTourActive,
  startOnboardingTour,
  syncTourOverlay,
  TourStepDef,
} from './tour';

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

interface AutostartStatus {
  supported: boolean;
  enabled: boolean;
  command: string | null;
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

interface MeshProfile {
  ratio: number;
  targetError: number;
  maxTexSize: number;
  webpQuality: number;
  stripTextures: boolean;
  useAutoLocks: boolean;
  mergeStaticByMaterial: boolean;
  preserveInstances: boolean;
  instanceMinCount: number;
  fitWebBudget: boolean;
  exportCompat: 'auto' | 'universal' | 'meshopt';
  shapeFirst?: boolean;
}

interface WebProfileInfo {
  version: number;
  profile: MeshProfile;
}

interface VideoMediaInfo {
  width: number;
  height: number;
  durationSecs: number;
  fps: number;
  bitrateBps: number;
  videoBitrateBps?: number;
  videoCodec: string | null;
  pixFmt: string | null;
  isHdrOr10bit: boolean;
  hasAudio: boolean;
  audioCodec: string | null;
  audioBitrateBps?: number;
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
  thumbnailDataUrl?: string | null;
}

interface BatchItem {
  id: string;
  path: string;
  fileName: string;
  kind: 'video' | 'mesh' | 'ledstudio';
  status: 'queued' | 'running' | 'done' | 'error' | 'cancelled';
  progressPct: number;
  progressMsg: string;
  inputBytes?: number;
  outputBytes?: number;
  savingsPct?: number;
  outputPath?: string;
  detail?: string;
  error?: string;
  qualityStatus?: QualityStatus;
  qualityMaxP95Mm?: number;
  qualityDegradedCount?: number;
  qualityMeasuredCount?: number;
  qualityPostMergeDegradedCount?: number;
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

type QualityStatus = 'ok' | 'degraded';
const QUALITY_EDGE_P95_FACTOR = 2.0;

interface MeshQualityItem {
  index: number;
  name: string;
  origTris: number;
  optTris: number;
  worldExtentM: number;
  p50Mm: number;
  p95Mm: number;
  p99Mm: number;
  maxMm: number;
  fwdP95Mm: number;
  revP95Mm: number;
  thresholdMm: number;
  normalP95Deg: number;
  edgeP95Mm?: number;
  edgeNormalP95Deg?: number;
  uvP95?: number;
  lostComponents: number;
  lostMinorComponents?: number;
  priorP95Mm?: number;
  uncheckedComponents?: number;
  areaRatio?: number;
  degraded: boolean;
  postMerge: boolean;
  restoredOriginal: boolean;
}

interface PrunedMeshInfo {
  index: number;
  name: string;
  origTris: number;
  reason: string;
  worldExtentM?: number;
  instanceCount?: number;
  degraded?: boolean;
}

interface QualityReport {
  status: QualityStatus;
  maxP95Mm: number;
  maxEdgeP95Mm?: number;
  maxErrorMm: number;
  degradedMeshCount: number;
  measuredMeshCount?: number;
  postMergeDegradedCount?: number;
  postMergeMeasuredCount?: number;
  uncheckedComponents?: number;
  worstMeshes: MeshQualityItem[];
  prunedMeshes: PrunedMeshInfo[];
  reasons: string[];
  measureMs: number;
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
  effectiveConfig?: MeshProfile;
  profileVersion?: number;
  configAdjustments?: string[];
  quality?: QualityReport;
}

interface UpdateInfo {
  current: string;
  latest: string;
  notes: string;
  available: boolean;
  canSelfUpdate?: boolean;
}

type UpdateDialogMode = 'confirm' | 'progress' | 'error' | 'whats-new';
type UpdatePhase = 'connecting' | 'downloading' | 'verifying' | 'extracting' | 'applying';

interface UpdateProgressEvent {
  phase: UpdatePhase;
  downloaded: number;
  total: number;
}

interface PendingPostUpdate {
  fromVersion: string;
  toVersion: string;
  notes: string;
}

interface WhatsNewInfo {
  version: string;
  fromVersion: string | null;
  notes: string;
}

const LANG_STORAGE_KEY = 'alpha-mesh-opt:lang';
const BRIDGE_PREF_STORAGE_KEY = 'alpha-mesh-opt:web-bridge-enabled';
const RECENT_JOBS_STORAGE_KEY = 'alpha-mesh-opt:recent-jobs-v1';
const LAST_SEEN_VERSION_STORAGE_KEY = 'alpha-mesh-opt:last-seen-version';
const PENDING_POST_UPDATE_STORAGE_KEY = 'alpha-mesh-opt:pending-post-update-v1';
const THEME_STORAGE_KEY_LEGACY_CHECK = 'alpha-mesh-opt:theme';

interface RecentJobEntry {
  fileName: string;
  kind: 'glb' | 'ledstudio' | 'video';
  beforeBytes: number;
  afterBytes: number;
  savingsPct: number;
  timestamp: number;
}

function loadBridgePreference(): boolean {
  try {
    return localStorage.getItem(BRIDGE_PREF_STORAGE_KEY) !== '0';
  } catch {
    return true;
  }
}

function loadRecentJobs(): RecentJobEntry[] {
  try {
    const raw = localStorage.getItem(RECENT_JOBS_STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed
      .filter(
        (item): item is RecentJobEntry =>
          Boolean(item) &&
          typeof item.fileName === 'string' &&
          (item.kind === 'glb' || item.kind === 'ledstudio' || item.kind === 'video') &&
          typeof item.beforeBytes === 'number' &&
          Number.isFinite(item.beforeBytes) &&
          typeof item.afterBytes === 'number' &&
          Number.isFinite(item.afterBytes) &&
          typeof item.savingsPct === 'number' &&
          Number.isFinite(item.savingsPct) &&
          typeof item.timestamp === 'number' &&
          Number.isFinite(item.timestamp)
      )
      .slice(0, 3);
  } catch {
    return [];
  }
}

function recordRecentJob(entry: RecentJobEntry): void {
  const existing = loadRecentJobs().filter(
    (item) => !(item.fileName === entry.fileName && item.kind === entry.kind)
  );
  const next = [entry, ...existing].slice(0, 3);
  state.recentJobs = next;
  try {
    localStorage.setItem(RECENT_JOBS_STORAGE_KEY, JSON.stringify(next));
  } catch {
    // Ignore storage restriction.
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

interface ParsedSemver {
  major: number;
  minor: number;
  patch: number;
  pre: string[];
}

function parseSemver(raw: string): ParsedSemver | null {
  const clean = raw.trim().replace(/^v/i, '').split('+', 1)[0];
  const m = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?$/.exec(clean);
  if (!m) return null;
  return {
    major: Number(m[1]),
    minor: Number(m[2]),
    patch: Number(m[3]),
    pre: m[4] ? m[4].split('.') : [],
  };
}

function compareSemver(aRaw: string, bRaw: string): number | null {
  const a = parseSemver(aRaw);
  const b = parseSemver(bRaw);
  if (!a || !b) return null;
  if (a.major !== b.major) return a.major - b.major;
  if (a.minor !== b.minor) return a.minor - b.minor;
  if (a.patch !== b.patch) return a.patch - b.patch;
  if (a.pre.length === 0 && b.pre.length === 0) return 0;
  if (a.pre.length === 0) return 1;
  if (b.pre.length === 0) return -1;
  const len = Math.max(a.pre.length, b.pre.length);
  for (let i = 0; i < len; i++) {
    const ai = a.pre[i];
    const bi = b.pre[i];
    if (ai === undefined) return -1;
    if (bi === undefined) return 1;
    if (ai === bi) continue;
    const aNum = /^\d+$/.test(ai);
    const bNum = /^\d+$/.test(bi);
    if (aNum && bNum) return Number(ai) - Number(bi);
    if (aNum) return -1;
    if (bNum) return 1;
    return ai < bi ? -1 : 1;
  }
  return 0;
}

function loadLastSeenVersion(): string | null {
  try {
    const v = localStorage.getItem(LAST_SEEN_VERSION_STORAGE_KEY)?.trim();
    return v && parseSemver(v) ? v : null;
  } catch {
    return null;
  }
}

function saveLastSeenVersion(version: string): void {
  try {
    localStorage.setItem(LAST_SEEN_VERSION_STORAGE_KEY, version.trim());
  } catch {
    // Ignore storage restriction.
  }
}

function loadPendingPostUpdate(): PendingPostUpdate | null {
  try {
    const raw = localStorage.getItem(PENDING_POST_UPDATE_STORAGE_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    if (
      parsed &&
      typeof parsed.fromVersion === 'string' &&
      typeof parsed.toVersion === 'string' &&
      typeof parsed.notes === 'string' &&
      parseSemver(parsed.fromVersion) &&
      parseSemver(parsed.toVersion)
    ) {
      return {
        fromVersion: parsed.fromVersion,
        toVersion: parsed.toVersion,
        notes: parsed.notes,
      };
    }
    return null;
  } catch {
    return null;
  }
}

function savePendingPostUpdate(info: PendingPostUpdate): void {
  try {
    localStorage.setItem(PENDING_POST_UPDATE_STORAGE_KEY, JSON.stringify(info));
  } catch {
    // Ignore storage restriction.
  }
}

function clearPendingPostUpdate(): void {
  try {
    localStorage.removeItem(PENDING_POST_UPDATE_STORAGE_KEY);
  } catch {
    // Ignore storage restriction.
  }
}

function hasExistingUserState(): boolean {
  try {
    return (
      hasSeenTour() ||
      localStorage.getItem(LANG_STORAGE_KEY) !== null ||
      localStorage.getItem(BRIDGE_PREF_STORAGE_KEY) !== null ||
      localStorage.getItem(RECENT_JOBS_STORAGE_KEY) !== null ||
      localStorage.getItem(THEME_STORAGE_KEY_LEGACY_CHECK) !== null
    );
  } catch {
    return false;
  }
}

function extractVersionChangelog(markdown: string, version: string): string {
  const cleanVer = version.trim().replace(/^v/i, '');
  if (!cleanVer) return '';
  const lines = markdown.replace(/\r\n?/g, '\n').split('\n');
  let start = -1;
  let end = lines.length;
  const verHeaderRe = /^##[ \t]+\[?v?([0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?)\b/;
  for (let i = 0; i < lines.length; i++) {
    if (start !== -1 && /^##[ \t]+/.test(lines[i])) {
      end = i;
      break;
    }
    const m = verHeaderRe.exec(lines[i]);
    if (!m) continue;
    if (start === -1 && compareSemver(m[1], cleanVer) === 0) {
      start = i + 1;
    }
  }
  if (start === -1) return '';
  return lines.slice(start, end).join('\n').trim();
}

function selectLocalizedReleaseNotes(rawNotes: string, lang: Lang): string {
  const normalized = rawNotes.replace(/\r\n?/g, '\n').trim();
  if (!normalized) return '';
  const lines = normalized.split('\n');
  const sections: Partial<Record<Lang, string[]>> = {};
  let currentLang: Lang | null = null;

  for (const line of lines) {
    const headingMatch = /^#{2,3}\s+(.+)$/.exec(line.trim());
    if (headingMatch) {
      const heading = headingMatch[1].toLowerCase();
      if (
        heading.includes('tiếng việt') ||
        heading.includes('tieng viet') ||
        heading === 'vi'
      ) {
        currentLang = 'vi';
        sections.vi ??= [];
        continue;
      }
      if (heading.includes('english') || heading === 'en') {
        currentLang = 'en';
        sections.en ??= [];
        continue;
      }
    }
    if (currentLang) {
      sections[currentLang]!.push(line);
    }
  }

  const chosen = sections[lang]?.join('\n').trim();
  if (chosen) return chosen;
  const fallback = (lang === 'vi' ? sections.en : sections.vi)?.join('\n').trim();
  if (fallback) return fallback;
  return normalized;
}

function formatInlineCode(escapedText: string): string {
  return escapedText.replace(/`([^`\n]+)`/g, '<code>$1</code>');
}

function formatInlineMarkdown(text: string): string {
  const parts = text.split('**');
  if (parts.length < 3) return formatInlineCode(esc(text));
  let out = '';
  for (let i = 0; i < parts.length; i++) {
    if (!parts[i]) continue;
    const escaped = formatInlineCode(esc(parts[i]));
    if (i % 2 === 1 && i < parts.length - 1) {
      out += `<strong>${escaped}</strong>`;
    } else if (i % 2 === 1) {
      out += `**${escaped}`;
    } else {
      out += escaped;
    }
  }
  return out;
}

function renderReleaseNotesHtml(rawNotes: string, lang: Lang): string {
  const localized = selectLocalizedReleaseNotes(rawNotes, lang);
  if (!localized) return '';

  const lines = localized.split('\n');
  const chunks: string[] = [];
  let inList = false;
  let inSubList = false;
  let hasOpenLi = false;

  const closeLists = () => {
    if (inSubList) {
      chunks.push('</ul>');
      inSubList = false;
    }
    if (hasOpenLi) {
      chunks.push('</li>');
      hasOpenLi = false;
    }
    if (inList) {
      chunks.push('</ul>');
      inList = false;
    }
  };

  for (const rawLine of lines) {
    const trimmed = rawLine.trim();
    if (!trimmed) continue;

    if (trimmed.startsWith('## ') || trimmed.startsWith('### ')) {
      closeLists();
      const headingText = trimmed.replace(/^#{2,3}\s+/, '').trim();
      chunks.push(`<h2 class="release-notes-h">${formatInlineMarkdown(headingText)}</h2>`);
      continue;
    }

    const bulletMatch = /^(\s*)[-*]\s+(.+)$/.exec(rawLine);
    if (bulletMatch) {
      const isSub = bulletMatch[1].length >= 2 && inList && hasOpenLi;
      const body = formatInlineMarkdown(bulletMatch[2].trim());
      if (isSub) {
        if (!inSubList) {
          chunks.push('<ul class="release-notes-sublist">');
          inSubList = true;
        }
        chunks.push(`<li>${body}</li>`);
      } else {
        if (inSubList) {
          chunks.push('</ul>');
          inSubList = false;
        }
        if (hasOpenLi) {
          chunks.push('</li>');
          hasOpenLi = false;
        }
        if (!inList) {
          chunks.push('<ul class="release-notes-list">');
          inList = true;
        }
        chunks.push(`<li>${body}`);
        hasOpenLi = true;
      }
      continue;
    }

    closeLists();
    chunks.push(`<p class="release-notes-p">${formatInlineMarkdown(trimmed)}</p>`);
  }

  closeLists();
  return `<div class="release-notes">${chunks.join('')}</div>`;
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
  helpCircle: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><path d="M9.6 9.5a2.6 2.6 0 0 1 4.9 1.1c0 1.8-2.5 2.2-2.5 3.6"/><circle cx="12" cy="17.2" r="0.6" fill="currentColor" stroke="none"/></svg>`,
  plug: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 3v4M15 3v4M6 7h12v4a6 6 0 0 1-12 0V7Z"/><path d="M12 17v4"/></svg>`,
  plugSm: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 3v4M15 3v4M6 7h12v4a6 6 0 0 1-12 0V7Z"/><path d="M12 17v4"/></svg>`,
  power: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3.5v7.5"/><path d="M7.05 6.8a7.5 7.5 0 1 0 9.9 0"/></svg>`,
  externalLink: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M14 5h5v5M10 14L19 5"/><path d="M19 14v4a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2h4"/></svg>`,
  globe: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><path d="M3.2 12h17.6M12 3a13.5 13.5 0 0 1 3.6 9 13.5 13.5 0 0 1-3.6 9 13.5 13.5 0 0 1-3.6-9A13.5 13.5 0 0 1 12 3Z"/></svg>`,
  externalArrow: `<svg class="icon ext-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M7 17L17 7M9 7h8v8"/></svg>`,
  cpu: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="6" y="6" width="12" height="12" rx="2"/><rect x="9.5" y="9.5" width="5" height="5" rx="0.8"/><path d="M9 2.5V6M15 2.5V6M9 18v3.5M15 18v3.5M2.5 9H6M2.5 15H6M18 9h3.5M18 15h3.5"/></svg>`,
  layers: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3L3 8l9 5 9-5-9-5Z"/><path d="M3 13l9 5 9-5"/><path d="M3 17.5l9 5 9-5"/></svg>`,
  clock: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><path d="M12 7v5l3.2 2"/></svg>`,
  gauge: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4.5 17.5a9 9 0 1 1 15 0"/><path d="M12 13l3.6-3.6"/><circle cx="12" cy="13" r="1.4"/></svg>`,
  activity: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 12h4l2.4-6.5L14 18.5 16.8 12H21"/></svg>`,
  code: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M8.5 8L4 12l4.5 4M15.5 8L20 12l-4.5 4M13.5 5.5l-3 13"/></svg>`,
  triangles: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3.5L21 19H3L12 3.5Z"/><path d="M12 3.5v15.5M7.5 11.2L16.5 11.2"/></svg>`,
  grid: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3.5" y="3.5" width="7" height="7" rx="1.2"/><rect x="13.5" y="3.5" width="7" height="7" rx="1.2"/><rect x="3.5" y="13.5" width="7" height="7" rx="1.2"/><rect x="13.5" y="13.5" width="7" height="7" rx="1.2"/></svg>`,
  target: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="8.5"/><circle cx="12" cy="12" r="4.5"/><circle cx="12" cy="12" r="1.4" fill="currentColor" stroke="none"/></svg>`,
  sparkles: `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3l1.7 5.3L19 10l-5.3 1.7L12 17l-1.7-5.3L5 10l5.3-1.7L12 3Z"/><path d="M18.5 15.5l.8 2.2 2.2.8-2.2.8-.8 2.2-.8-2.2-2.2-.8 2.2-.8.8-2.2Z"/></svg>`,
  play: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="6.5,4.8 19.2,12 6.5,19.2"/></svg>`,
  copy: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15H4.5A1.5 1.5 0 0 1 3 13.5v-9A1.5 1.5 0 0 1 4.5 3h9A1.5 1.5 0 0 1 15 4.5V5"/></svg>`,
  refresh: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20 11a8 8 0 1 0 1.2 4.3"/><path d="M20 4.5V11h-6.5"/></svg>`,
  list: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 6h11M9 12h11M9 18h11"/><circle cx="4.5" cy="6" r="1" fill="currentColor" stroke="none"/><circle cx="4.5" cy="12" r="1" fill="currentColor" stroke="none"/><circle cx="4.5" cy="18" r="1" fill="currentColor" stroke="none"/></svg>`,
  plus: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 5v14M5 12h14"/></svg>`,
  trash: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 7h16M9.5 7V4.5h5V7M6.5 7l.8 12.2a1.5 1.5 0 0 0 1.5 1.3h6.4a1.5 1.5 0 0 0 1.5-1.3L17.5 7"/></svg>`,
  zap: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M13 2.5L4.5 13h6.5l-1 8.5L19.5 11H13l0-8.5Z"/></svg>`,
  hardDrive: `<svg class="icon icon-sm" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 13.5l2.2-7.5A1.8 1.8 0 0 1 7.9 4.5h8.2a1.8 1.8 0 0 1 1.7 1.5L20 13.5"/><rect x="3.5" y="13.5" width="17" height="6" rx="1.6"/><circle cx="16.8" cy="16.5" r="0.8" fill="currentColor" stroke="none"/></svg>`,
  flagVn: `<svg class="flag-icon" viewBox="0 0 18 12" aria-hidden="true"><rect width="18" height="12" fill="#da251d"/><polygon points="9,2.2 10.05,5.25 13.25,5.25 10.65,7.15 11.65,10.2 9,8.3 6.35,10.2 7.35,7.15 4.75,5.25 7.95,5.25" fill="#ffcd00"/></svg>`,
  flagEn: `<svg class="flag-icon" viewBox="0 0 18 12" aria-hidden="true"><rect width="18" height="12" fill="#012169"/><path d="M0 0L18 12M18 0L0 12" stroke="#fff" stroke-width="2.4"/><path d="M0 0L18 12M18 0L0 12" stroke="#c8102e" stroke-width="1.1"/><path d="M9 0V12M0 6H18" stroke="#fff" stroke-width="3.6"/><path d="M9 0V12M0 6H18" stroke="#c8102e" stroke-width="2"/></svg>`,
};

type VideoMaxHeightOption = 1080 | 720 | 540 | 480 | 360 | 0;
type VideoCrfOption = 22 | 24 | 28 | 32;
type VideoPresetId = 'web25' | 'led1080' | 'web720' | 'long480' | 'tiny360' | 'custom';
type StagePresetId = 'web1pass' | 'highDetail' | 'ultraLight' | 'custom';

function normalizeVideoMaxHeight(val: number): VideoMaxHeightOption {
  if (val === 0 || val === 360 || val === 480 || val === 540 || val === 720 || val === 1080) {
    return val;
  }
  return 1080;
}

function normalizeVideoCrf(val: number): VideoCrfOption {
  if (val <= 22) return 22;
  if (val <= 25) return 24;
  if (val <= 30) return 28;
  return 32;
}

const state = {
  lang: initialLang as Lang,
  theme: initialTheme as ThemePreference,
  caps: null as Capabilities | null,
  webProfile: null as MeshProfile | null,
  webProfileVersion: null as number | null,
  webProfileError: '',
  bridge: null as BridgeStatusSnapshot | null,
  bridgeBusy: false,
  autostart: null as AutostartStatus | null,
  autostartBusy: false,
  ffmpeg: null as FfmpegStatus | null,
  ffmpegChecked: false,
  inputPath: '',
  analysis: null as AnalysisReport | null,
  videoAnalysis: null as VideoAnalysisReport | null,
  lockedMeshes: new Set<number>(),
  meshQuery: '',
  ratioPct: 100,
  texMode: 'keep' as '2048' | '1024' | 'keep' | 'strip',
  exportCompat: 'auto' as 'auto' | 'universal' | 'meshopt',
  mergeStatic: false,
  preserveInstances: false,
  fitWebBudget: false,
  optimizeCharacters: false,
  optimizeVideos: false,
  optimizeVideosUserTouched: false,
  videoMaxHeight: 1080 as VideoMaxHeightOption,
  videoMaxFps: 30 as 30 | 60 | 0,
  videoCrf: 24 as VideoCrfOption,
  videoCodec: 'h264' as 'h264' | 'vp9',
  videoStripAudio: false,
  videoHwAccel: true,
  videoPreset: 'web720' as VideoPresetId,
  videoTargetSizeMb: null as number | null,
  videoAdvOpen: false,
  stagePreset: 'web1pass' as StagePresetId,
  stageAdvOpen: false,
  batchQueue: [] as BatchItem[],
  batchRunning: false,
  batchCancelRequested: false,
  batchOutDir: null as string | null,
  copiedPath: null as string | null,
  projectPassword: null as string | null,
  passwordPrompt: null as { path: string; wrongPassword: boolean } | null,
  busy: false,
  isDragging: false,
  progressPct: 0,
  progressMsg: '',
  errorMsg: '',
  result: null as OptimizationReport | null,
  dropPickerOpen: false,
  selectedDropMeshes: new Set<number>(),
  lastOutputPath: null as string | null,
  lastOutputMode: 'glb' as 'glb' | 'ledstudio',
  videoResult: null as VideoOptimizationReport | null,
  update: null as UpdateInfo | null,
  whatsNew: null as WhatsNewInfo | null,
  whatsNewShown: false,
  updating: false,
  updateDialogOpen: false,
  updateDialogAutoShown: false,
  updateDialogMode: 'confirm' as UpdateDialogMode,
  updatePhase: 'connecting' as UpdatePhase,
  updateDownloaded: 0,
  updateTotal: 0,
  updateCancelling: false,
  updateError: '',
  recentJobs: loadRecentJobs() as RecentJobEntry[],
};

const TOUR_STEPS: TourStepDef[] = [
  {
    id: 'bridge',
    selector: '#webBridgeBtn',
    titleVi: 'Web Bridge tự bật sẵn (:47821)',
    titleEn: 'Web Bridge Auto-Enabled (:47821)',
    bodyVi:
      'Cổng cục bộ 127.0.0.1:47821 giúp Alpha LED Studio Web gửi model 3D nặng & video về máy xử lý 100% offline. Khi bấm × đóng cửa sổ, ứng dụng sẽ thu gọn xuống khay hệ thống (System Tray) để giữ kết nối Web luôn sống.',
    bodyEn:
      'Localhost port 127.0.0.1:47821 lets Alpha LED Studio Web offload heavy 3D stages & videos to your machine 100% offline. Closing the window (×) minimizes to the System Tray so Web Bridge stays connected.',
  },
  {
    id: 'autostart',
    selector: '#autostartBtn',
    titleVi: 'Chạy nền cùng Windows',
    titleEn: 'Auto-Run in System Tray',
    bodyVi:
      'Bật tùy chọn này để mỗi lần khởi động Windows, Local Bridge tự sẵn sàng gọn nhẹ ở khay hệ thống — bạn chỉ cần mở thẳng trình duyệt mà không cần nhớ mở lại ứng dụng.',
    bodyEn:
      'Enable this so Local Bridge quietly starts in your System Tray when Windows boots — open the web studio anytime without having to launch the desktop app manually.',
  },
  {
    id: 'open-web',
    selector: '#openWebStudioBtn',
    titleVi: 'Mở Alpha LED Studio Web 1 chạm',
    titleEn: 'One-Click Alpha LED Studio Web',
    bodyVi:
      'Bấm nút này để mở thẳng sân khấu 3D trên trình duyệt và tự kích hoạt nhận diện Local Bridge tức thì. Nếu trình duyệt hỏi quyền Local Network Access lần đầu, chỉ cần chọn Cho phép (Allow).',
    bodyEn:
      'Click here to open the 3D stage in your browser and trigger instant Local Bridge detection. On first connection, click Allow if Chrome/Edge/Brave prompts for Local Network Access.',
  },
  {
    id: 'dropzone',
    selector: '#dropZone',
    titleVi: 'Hoặc kéo thả trực tiếp tại đây',
    titleEn: 'Or Drag & Drop Directly Here',
    bodyVi:
      'Kéo thả .FBX, .GLB, .OBJ, dự án .LEDSTUDIO hoặc Video 4K vào đây để xử lý thủ công hoàn toàn offline, tự kiểm tra và khóa từng bề mặt màn LED trước khi xuất.',
    bodyEn:
      'Drop .FBX, .GLB, .OBJ, .LEDSTUDIO projects, or 4K videos here for full manual offline optimization with per-mesh LED lock control before exporting.',
  },
];

function launchOnboardingTour(restoreFocusTo?: HTMLElement | null): boolean {
  if (
    state.busy ||
    state.batchRunning ||
    state.updating ||
    state.passwordPrompt ||
    state.updateDialogOpen
  ) {
    return false;
  }
  return startOnboardingTour({
    getLang: () => state.lang,
    steps: TOUR_STEPS,
    restoreFocusTo: restoreFocusTo ?? null,
  });
}

function maybeStartOnboardingTour(): void {
  if (
    hasSeenTour() ||
    isTourActive() ||
    state.caps?.startedByBridgeUrl ||
    state.caps?.initialFile ||
    state.analysis ||
    state.videoAnalysis ||
    state.busy ||
    state.batchRunning ||
    state.updating ||
    state.passwordPrompt ||
    state.updateDialogOpen ||
    getUpdateDialog()?.open
  ) {
    return;
  }
  launchOnboardingTour();
}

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
  if (state.busy || state.batchRunning || state.updating) return;
  const selfUpdate = state.update?.canSelfUpdate !== false;
  const dialog = getUpdateDialog();
  const useModal = supportsNativeDialog(dialog);
  state.errorMsg = '';
  state.updateError = '';
  state.updateCancelling = false;

  if (selfUpdate) {
    if (state.update) {
      savePendingPostUpdate({
        fromVersion: state.update.current,
        toVersion: state.update.latest,
        notes: state.update.notes,
      });
    }
    state.updating = true;
    state.updateDialogMode = 'progress';
    state.updatePhase = 'connecting';
    state.updateDownloaded = 0;
    state.updateTotal = 0;
    if (useModal) {
      state.updateDialogOpen = true;
      syncUpdateDialog();
      if (!dialog.open) {
        dialog.showModal();
      }
    }
  }
  render();

  const onProgress = new Channel<UpdateProgressEvent>();
  onProgress.onmessage = (ev) => {
    if (!state.updating || state.updateDialogMode !== 'progress') return;
    state.updatePhase = ev.phase;
    state.updateDownloaded = ev.downloaded;
    state.updateTotal = ev.total;
    updateUpdateDialogProgressDomOnly();
  };

  try {
    await invoke('install_update', { onProgress }); // Windows exits and restarts; macOS opens download page
    if (!selfUpdate) {
      state.updating = false;
      render();
    }
  } catch (err) {
    clearPendingPostUpdate();
    const msg = String(err);
    state.updating = false;
    state.updateCancelling = false;
    if (msg.includes('UPDATE_CANCELLED')) {
      state.updateDialogMode = 'confirm';
      state.updateError = '';
      if (useModal) {
        dialog.setAttribute('closedby', 'any');
        if (dialog.open) {
          dialog.close();
        }
      }
      state.updateDialogOpen = false;
      render();
      return;
    }
    state.updateDialogMode = 'error';
    state.updateError = msg;
    if (useModal) {
      dialog.setAttribute('closedby', 'any');
      state.updateDialogOpen = true;
      syncUpdateDialog();
      if (!dialog.open) {
        dialog.showModal();
      }
    } else {
      state.errorMsg = msg;
    }
    render();
  }
}

async function cancelUpdateDownload() {
  if (!state.updating || state.updateCancelling || state.updatePhase === 'applying') return;
  state.updateCancelling = true;
  updateUpdateDialogProgressDomOnly();
  try {
    await invoke<boolean>('cancel_optimization');
  } catch (err) {
    console.warn('cancel_optimization (update) failed:', err);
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
  return /\.(mp4|mov|webm|mkv|m4v|avi|ogv|ts|m2ts|flv|wmv)$/i.test(filePath.trim());
}

function isSupportedInputPath(filePath: string): boolean {
  return /\.(glb|gltf|fbx|obj|ledstudio|mp4|mov|webm|mkv|m4v|avi|ogv|ts|m2ts|flv|wmv)$/i.test(
    filePath.trim()
  );
}

function inferBatchKind(filePath: string): 'video' | 'mesh' | 'ledstudio' {
  if (isVideoFilePath(filePath)) return 'video';
  if (/\.ledstudio$/i.test(filePath.trim())) return 'ledstudio';
  return 'mesh';
}

function joinOutputPath(
  inPath: string,
  outDir: string | null,
  ext: 'glb' | 'ledstudio' | 'mp4' | 'webm',
  usedOutPaths?: Set<string>
): string {
  const defaultFull = defaultOutPath(inPath, ext);
  const candidate = !outDir
    ? defaultFull
    : (() => {
        const fileName = defaultFull.split(/[/\\]/).pop() || `output-optimized.${ext}`;
        const sep = outDir.includes('\\') ? '\\' : '/';
        const cleanDir = outDir.replace(/[/\\]+$/, '');
        return `${cleanDir}${sep}${fileName}`;
      })();
  if (!usedOutPaths) return candidate;
  const key = candidate.toLowerCase();
  if (!usedOutPaths.has(key)) {
    usedOutPaths.add(key);
    return candidate;
  }
  const dot = candidate.lastIndexOf('.');
  const stem = dot > 0 ? candidate.slice(0, dot) : candidate;
  let n = 2;
  while (n < 10_000) {
    const next = `${stem}-${n}.${ext}`;
    if (!usedOutPaths.has(next.toLowerCase())) {
      usedOutPaths.add(next.toLowerCase());
      return next;
    }
    n += 1;
  }
  return candidate;
}

function detectVideoPreset(): VideoPresetId {
  if (state.videoTargetSizeMb !== null) return 'web25';
  if (state.videoMaxHeight === 1080 && state.videoCrf === 24) return 'led1080';
  if (state.videoMaxHeight === 720 && state.videoCrf === 24) return 'web720';
  if (state.videoMaxHeight === 480 && state.videoCrf === 28) return 'long480';
  if (state.videoMaxHeight === 360 && state.videoCrf === 32) return 'tiny360';
  return 'custom';
}

function applyVideoPreset(preset: VideoPresetId) {
  state.videoPreset = preset;
  if (preset === 'web25') {
    state.videoTargetSizeMb = state.videoTargetSizeMb ?? 24;
    state.videoMaxHeight = 1080;
    state.videoMaxFps = 30;
    state.videoCrf = 28;
    state.videoCodec = 'h264';
  } else if (preset === 'led1080') {
    state.videoTargetSizeMb = null;
    state.videoMaxHeight = 1080;
    state.videoMaxFps = 30;
    state.videoCrf = 24;
  } else if (preset === 'web720') {
    state.videoTargetSizeMb = null;
    state.videoMaxHeight = 720;
    state.videoMaxFps = 30;
    state.videoCrf = 24;
  } else if (preset === 'long480') {
    state.videoTargetSizeMb = null;
    state.videoMaxHeight = 480;
    state.videoMaxFps = 30;
    state.videoCrf = 28;
  } else if (preset === 'tiny360') {
    state.videoTargetSizeMb = null;
    state.videoMaxHeight = 360;
    state.videoMaxFps = 30;
    state.videoCrf = 32;
  }
}

function texModeFromProfile(p: MeshProfile): '2048' | '1024' | 'keep' | 'strip' {
  if (p.stripTextures) return 'strip';
  if (p.maxTexSize === 2048) return '2048';
  if (p.maxTexSize === 1024) return '1024';
  return 'keep';
}

function resolveMaxTexSize(): number {
  return state.texMode === '2048' ? 2048 : state.texMode === '1024' ? 1024 : 0;
}

function matchesDefaultAutoLocks(a: AnalysisReport, locked: Set<number>): boolean {
  let expectedCount = 0;
  for (const m of a.meshes) {
    if (m.hardLocked || m.autoLocked) {
      expectedCount += 1;
      if (!locked.has(m.index)) return false;
    }
  }
  return locked.size === expectedCount;
}

function applyWebProfileToState(p: MeshProfile) {
  state.fitWebBudget = p.fitWebBudget;
  state.ratioPct = Math.round(p.ratio * 100);
  state.texMode = texModeFromProfile(p);
  state.mergeStatic = p.mergeStaticByMaterial;
  state.preserveInstances = p.preserveInstances;
  state.exportCompat = p.exportCompat;
}

function applyStagePreset(preset: StagePresetId) {
  state.stagePreset = preset;
  if (preset === 'web1pass') {
    if (state.webProfile) {
      applyWebProfileToState(state.webProfile);
    }
  } else if (preset === 'highDetail') {
    state.fitWebBudget = false;
    state.ratioPct = 80;
    state.texMode = '2048';
    state.mergeStatic = false;
    state.preserveInstances = true;
    state.exportCompat = 'universal';
  } else if (preset === 'ultraLight') {
    state.fitWebBudget = true;
    state.ratioPct = 75;
    state.texMode = '1024';
    state.mergeStatic = true;
    state.preserveInstances = true;
    state.exportCompat = 'meshopt';
  }
}

interface VideoForecast {
  estBytes: number;
  minBytes: number;
  maxBytes: number;
  savingsPct: number;
  willLikelyBloat: boolean;
  effectiveHeight: number;
  effectiveKbps: number;
}

function estimateVideoOutput(v: VideoAnalysisReport): VideoForecast {
  const dur = Math.max(1, v.info.durationSecs || 1);
  const srcShort = Math.max(2, Math.min(v.info.width, v.info.height));
  const srcLong = Math.max(2, Math.max(v.info.width, v.info.height));
  const srcPixels = srcShort * srcLong;
  const srcAudioKbps = v.info.hasAudio
    ? Math.round((v.info.audioBitrateBps || 128_000) / 1000)
    : 0;
  const srcVideoKbps = v.info.videoBitrateBps
    ? v.info.videoBitrateBps / 1000
    : Math.max(120, ((v.fileBytes * 8) / dur / 1000) - srcAudioKbps);

  if (state.videoTargetSizeMb !== null) {
    const targetMb = Math.max(1, Math.min(2000, state.videoTargetSizeMb));
    const twoPass = state.videoCodec === 'vp9' ? v.ffmpeg.hasVp9 : v.ffmpeg.hasX264;
    const margin = twoPass ? 0.97 : 0.92;
    const totalKbps = ((targetMb * 1_048_576 * 8) / dur / 1000) * margin;
    const tierAudio = totalKbps < 420 ? 64 : totalKbps < 1100 ? 96 : 128;
    const budgetAudioCap = Math.max(32, Math.floor(totalKbps * 0.18));
    const baseAudio = Math.min(tierAudio, budgetAudioCap);
    const audioKbps = state.videoStripAudio || !v.info.hasAudio
      ? 0
      : Math.max(32, Math.min(srcAudioKbps || baseAudio, baseAudio));
    const rawVideoKbps = Math.max(64, Math.min(12_000, totalKbps - audioKbps));
    // Mirror Rust plan_target_size_video: if source bitrate already fits inside budget, fall through to CRF/remux.
    if (rawVideoKbps < srcVideoKbps * 0.95) {
      const videoKbps = Math.max(64, Math.min(rawVideoKbps, Math.round(srcVideoKbps * 0.92)));
      const autoH = videoKbps < 340 ? 360 : videoKbps < 650 ? 480 : videoKbps < 1050 ? 540 : videoKbps < 2200 ? 720 : 1080;
      const effH = Math.min(srcShort, state.videoMaxHeight > 0 ? Math.min(state.videoMaxHeight, autoH) : autoH);
      const estBytes = Math.round(((videoKbps + audioKbps) * 1000 * dur) / 8 * (twoPass ? 1.02 : 1.04));
      const savingsPct = v.fileBytes > 0 ? Math.round((1 - estBytes / v.fileBytes) * 100) : 0;
      return {
        estBytes,
        minBytes: Math.round(estBytes * (twoPass ? 0.94 : 0.88)),
        maxBytes: Math.round(estBytes * (twoPass ? 1.02 : 1.06)),
        savingsPct,
        willLikelyBloat: estBytes >= v.fileBytes * 0.96,
        effectiveHeight: effH,
        effectiveKbps: Math.round(videoKbps),
      };
    }
  }

  const effH = state.videoMaxHeight > 0 ? Math.min(srcShort, state.videoMaxHeight) : srcShort;
  const scale = effH / srcShort;
  const outPixels = Math.max(1, srcPixels * scale * scale);
  const pxRatio = Math.min(1, Math.max(0.12, outPixels / srcPixels));
  const srcFps = v.info.fps > 0 ? v.info.fps : 30;
  const effFps = state.videoMaxFps > 0 && srcFps > state.videoMaxFps ? state.videoMaxFps : srcFps;
  const fpsRatio = Math.pow(effFps / Math.max(1, srcFps), 0.65);

  const crfMult = state.videoCrf === 22 ? 1.12 : state.videoCrf === 24 ? 0.92 : state.videoCrf === 28 ? 0.64 : 0.42;
  const smartCpuRoute =
    state.videoCodec === 'h264' &&
    v.ffmpeg.hasX264 &&
    srcVideoKbps < 1500 &&
    outPixels * effFps <= 1920 * 1080 * 30;
  const codecMult = state.videoCodec === 'vp9' ? 0.78 : (state.videoHwAccel && !smartCpuRoute) ? 1.06 : 1.0;

  // Blend pixel-budget estimate with source bitrate scaling so high-bitrate 4K drops sharply
  // while already-tight 720p 12fps clips report realistic modest/bloat behavior.
  const basePixKbps =
    effH >= 1080 ? 4200 : effH >= 720 ? 2200 : effH >= 540 ? 1350 : effH >= 480 ? 950 : 560;
  const pixTarget = basePixKbps * Math.pow(effFps / 30, 0.65) * crfMult * codecMult;
  const srcScaled = srcVideoKbps * Math.pow(pxRatio, 0.75) * fpsRatio * crfMult * codecMult;
  const estVideoKbps = Math.max(140, Math.min(pixTarget, srcScaled));

  const outAudioKbps = state.videoStripAudio || !v.info.hasAudio
    ? 0
    : Math.min(128, srcAudioKbps > 0 ? srcAudioKbps : 128);
  const estBytes = Math.round(((estVideoKbps + outAudioKbps) * 1000 * dur) / 8 * 1.03);
  const savingsPct = v.fileBytes > 0 ? Math.round((1 - estBytes / v.fileBytes) * 100) : 0;

  return {
    estBytes,
    minBytes: Math.round(estBytes * 0.82),
    maxBytes: Math.round(estBytes * 1.18),
    savingsPct,
    willLikelyBloat: estBytes >= v.fileBytes * 0.95,
    effectiveHeight: effH,
    effectiveKbps: Math.round(estVideoKbps),
  };
}

function stepDownVideoLighter() {
  if (state.videoTargetSizeMb !== null) {
    state.videoTargetSizeMb = Math.max(5, Math.round(state.videoTargetSizeMb * 0.65));
    state.videoPreset = 'web25';
  } else if (state.videoMaxHeight === 0 || state.videoMaxHeight >= 1080) {
    applyVideoPreset('web720');
  } else if (state.videoMaxHeight >= 720) {
    applyVideoPreset('long480');
  } else if (state.videoMaxHeight >= 480) {
    applyVideoPreset('tiny360');
  } else {
    state.videoTargetSizeMb = 15;
    state.videoPreset = 'web25';
  }
  render();
}

async function revealInFolder(path: string) {
  try {
    await invoke('reveal_in_folder', { path });
  } catch (err) {
    state.errorMsg = String(err);
    render();
  }
}

async function openLocalFile(path: string) {
  try {
    await invoke('open_local_file', { path });
  } catch (err) {
    state.errorMsg = String(err);
    render();
  }
}

async function copyFilePath(path: string) {
  try {
    await navigator.clipboard.writeText(path);
    state.copiedPath = path;
    render();
    window.setTimeout(() => {
      if (state.copiedPath === path) {
        state.copiedPath = null;
        render();
      }
    }, 1800);
  } catch {
    // Clipboard unavailable; ignore quietly.
  }
}

function addPathsToBatch(paths: string[]) {
  if (state.busy || state.batchRunning || state.updating) return;
  const valid = paths.filter((p) => p && isSupportedInputPath(p));
  if (valid.length === 0) return;
  const existing = new Set(state.batchQueue.map((item) => item.path.toLowerCase()));
  for (const p of valid) {
    if (existing.has(p.toLowerCase())) continue;
    existing.add(p.toLowerCase());
    const fileName = p.split(/[/\\]/).pop() || p;
    state.batchQueue.push({
      id: `${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
      path: p,
      fileName,
      kind: inferBatchKind(p),
      status: 'queued',
      progressPct: 0,
      progressMsg: '',
    });
  }
  state.analysis = null;
  state.videoAnalysis = null;
  state.result = null;
  state.videoResult = null;
  state.errorMsg = '';
  render();
}

async function pickBatchOutputDir() {
  if (state.busy || state.batchRunning) return;
  const selected = await open({
    directory: true,
    multiple: false,
    title: t(state.lang, 'Chọn thư mục xuất cho hàng đợi', 'Choose Output Folder for Batch Queue'),
  });
  if (typeof selected === 'string' && selected.length > 0) {
    state.batchOutDir = selected;
    render();
  }
}

async function runBatchQueue() {
  if (state.batchRunning || state.busy || state.updating) return;
  const hasPending = state.batchQueue.some(
    (it) => it.status === 'queued' || it.status === 'error' || it.status === 'cancelled'
  );
  if (!hasPending) return;
  const hasPending3d = state.batchQueue.some(
    (it) =>
      (it.status === 'queued' || it.status === 'error' || it.status === 'cancelled') &&
      (it.kind === 'mesh' || it.kind === 'ledstudio')
  );
  if (hasPending3d && !state.webProfile) {
    state.errorMsg = t(
      state.lang,
      'Chưa nạp được cấu hình mặc định từ lõi Rust (get_web_profile) — đã tạm khóa xuất 3D để tránh sai lệch tỷ lệ.',
      'Default Web profile could not be loaded from Rust core (get_web_profile) — 3D export is disabled to avoid corrupting ratios.'
    );
    render();
    return;
  }

  state.batchRunning = true;
  state.batchCancelRequested = false;
  state.errorMsg = '';
  const usedOutPaths = new Set<string>();
  for (const existing of state.batchQueue) {
    if (existing.outputPath) usedOutPaths.add(existing.outputPath.toLowerCase());
  }
  render();

  const attempted = new Set<string>();
  while (true) {
    const item = state.batchQueue.find(
      (it) =>
        !attempted.has(it.id) &&
        (it.status === 'queued' || it.status === 'error' || it.status === 'cancelled')
    );
    if (!item) break;
    attempted.add(item.id);
    if (state.batchCancelRequested) {
      item.status = 'cancelled';
      item.progressMsg = t(state.lang, 'Đã hủy', 'Cancelled');
      continue;
    }
    item.status = 'running';
    item.progressPct = 5;
    item.error = undefined;
    item.progressMsg = t(state.lang, 'Đang khởi chạy...', 'Starting...');
    render();

    const onProgress = new Channel<ProgressEvent>();
    onProgress.onmessage = (ev) => {
      const pct = ev.total > 0 ? Math.min(99, Math.round((ev.done / ev.total) * 100)) : 50;
      item.progressPct = ev.phase === 'done' ? 100 : Math.max(4, pct);
      item.progressMsg = ev.message;
      const fill = document.getElementById(`batchFill-${item.id}`);
      const lbl = document.getElementById(`batchLbl-${item.id}`);
      if (fill) fill.style.width = `${item.progressPct}%`;
      if (lbl) lbl.textContent = `${item.progressPct}% · ${ev.message}`;
    };

    try {
      if (item.kind === 'video') {
        const outExt = state.videoCodec === 'vp9' ? 'webm' : 'mp4';
        const outPath = joinOutputPath(item.path, state.batchOutDir, outExt, usedOutPaths);
        const report = await invoke<VideoOptimizationReport>('optimize_video', {
          req: {
            inputPath: item.path,
            outputPath: outPath,
            maxHeight: state.videoMaxHeight,
            maxFps: state.videoMaxFps,
            crf: state.videoCrf,
            codec: state.videoCodec,
            stripAudio: state.videoStripAudio,
            audioKbps: 128,
            targetSizeMb: state.videoTargetSizeMb,
            hwAccel: state.videoHwAccel,
            ffmpegDir: null,
          },
          onProgress,
        });
        item.status = 'done';
        item.progressPct = 100;
        item.inputBytes = report.inputBytes;
        item.outputBytes = report.outputBytes;
        item.savingsPct = report.byteSavingsPct;
        item.outputPath = report.outputPath;
        item.detail = `${report.afterWidth}×${report.afterHeight} · ${report.encoderUsed}`;
        recordRecentJob({
          fileName: item.fileName,
          kind: 'video',
          beforeBytes: report.inputBytes,
          afterBytes: report.outputBytes,
          savingsPct: report.byteSavingsPct,
          timestamp: Date.now(),
        });
      } else {
        const isLed = item.kind === 'ledstudio';
        const outExt = isLed ? 'ledstudio' : 'glb';
        const outPath = joinOutputPath(item.path, state.batchOutDir, outExt, usedOutPaths);
        const maxTexSize = resolveMaxTexSize();
        const report = await invoke<OptimizationReport>('optimize_stage', {
          req: {
            inputPath: item.path,
            outputPath: outPath,
            ratio: state.ratioPct / 100,
            maxTexSize,
            webpQuality: state.webProfile?.webpQuality,
            stripTextures: state.texMode === 'strip',
            mergeStaticByMaterial: state.mergeStatic,
            preserveInstances: state.preserveInstances,
            instanceMinCount: state.webProfile?.instanceMinCount,
            fitWebBudget: state.fitWebBudget,
            exportCompat: state.exportCompat,
            lockedMeshes: [],
            useAutoLocks: state.webProfile?.useAutoLocks,
            memoryLimitMb: 2048,
            password: null,
            optimizeCharacters: false,
            optimizeVideos: Boolean(isLed && hasFfmpegAvailable()),
            videoConfig:
              isLed && hasFfmpegAvailable()
                ? {
                    maxHeight: state.videoMaxHeight,
                    maxFps: state.videoMaxFps,
                    crf: state.videoCrf,
                    codec: state.videoCodec,
                    stripAudio: state.videoStripAudio,
                    audioKbps: 128,
                    targetSizeMb: state.videoTargetSizeMb,
                    hwAccel: state.videoHwAccel,
                    ffmpegDir: null,
                  }
                : null,
          },
          onProgress,
        });
        item.status = 'done';
        item.progressPct = 100;
        item.inputBytes = report.inputBytes;
        item.outputBytes = report.outputBytes;
        item.savingsPct = report.byteSavingsPct;
        item.outputPath = report.outputPath;
        item.detail = `${report.afterTris.toLocaleString()} tris · ${report.meshCount} mesh`;
        item.qualityStatus = report.quality?.status;
        item.qualityMaxP95Mm = report.quality?.maxP95Mm;
        item.qualityDegradedCount = report.quality?.degradedMeshCount;
        item.qualityMeasuredCount = report.quality?.measuredMeshCount;
        item.qualityPostMergeDegradedCount = report.quality?.postMergeDegradedCount;
        recordRecentJob({
          fileName: item.fileName,
          kind: isLed ? 'ledstudio' : 'glb',
          beforeBytes: report.inputBytes,
          afterBytes: report.outputBytes,
          savingsPct: report.byteSavingsPct,
          timestamp: Date.now(),
        });
      }
    } catch (err) {
      const msg = String(err);
      if (state.batchCancelRequested || /cancel/i.test(msg)) {
        item.status = 'cancelled';
        item.progressMsg = t(state.lang, 'Đã hủy', 'Cancelled');
      } else {
        item.status = 'error';
        item.error = msg;
      }
    }
    render();
  }

  state.batchRunning = false;
  state.batchCancelRequested = false;
  render();
  maybeAutoShowUpdateDialog();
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
  if (!filePath || state.busy || state.batchRunning || state.updating) return;
  closeOnboardingTour(false);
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
      state.videoMaxHeight = normalizeVideoMaxHeight(report.recommendedMaxHeight);
      state.videoMaxFps = report.recommendedMaxFps === 0 ? 0 : 30;
      state.videoCrf = normalizeVideoCrf(report.recommendedCrf);
      state.videoTargetSizeMb = null;
      state.videoPreset = detectVideoPreset();
      state.videoCodec = 'h264';
      state.videoStripAudio = false;
      state.videoHwAccel = Boolean(report.ffmpeg?.hwAccel?.available);
      state.batchQueue = [];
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
    applyStagePreset('web1pass');
    state.batchQueue = [];
    state.lockedMeshes = new Set<number>();
    state.dropPickerOpen = false;
    state.selectedDropMeshes.clear();
    state.lastOutputPath = null;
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

async function browseInputFile(forceBatch = false) {
  if (state.busy || state.batchRunning || state.updating) return;
  const selected = await open({
    multiple: true,
    title: forceBatch
      ? t(state.lang, 'Chọn nhiều file vào Hàng đợi nén', 'Select Multiple Files for Batch Queue')
      : t(
          state.lang,
          'Chọn 1 hoặc nhiều file 3D, .ledstudio, Video',
          'Select One or More 3D, .ledstudio, or Video Files'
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
          'm2ts',
        ],
      },
      {
        name: 'Video (.mp4, .mov, .webm, .mkv, .m2ts)',
        extensions: ['mp4', 'mov', 'webm', 'mkv', 'm4v', 'avi', 'm2ts'],
      },
      { name: 'All Files', extensions: ['*'] },
    ],
  });
  const paths = (selected ?? []).filter((s): s is string => typeof s === 'string' && s.length > 0);
  if (paths.length === 0) return;
  if (forceBatch || paths.length > 1 || state.batchQueue.length > 0) {
    addPathsToBatch(paths);
  } else {
    await analyzePath(paths[0]);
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
        targetSizeMb: state.videoTargetSizeMb,
        hwAccel: state.videoHwAccel,
        ffmpegDir: null,
      },
      onProgress,
    });
    state.videoResult = report;
    recordRecentJob({
      fileName: state.videoAnalysis.fileName,
      kind: 'video',
      beforeBytes: report.inputBytes,
      afterBytes: report.outputBytes,
      savingsPct: report.byteSavingsPct,
      timestamp: Date.now(),
    });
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

async function runOptimize(
  mode: 'glb' | 'ledstudio' = 'glb',
  opts?: { shapeFirst?: boolean; dropMeshes?: number[]; reuseOutputPath?: string }
) {
  if (!state.analysis || !state.inputPath || state.busy || state.updating) return;
  if (!state.webProfile) {
    state.errorMsg = t(
      state.lang,
      'Chưa nạp được cấu hình mặc định từ lõi Rust (get_web_profile) — đã tạm khóa xuất 3D để tránh sai lệch tỷ lệ.',
      'Default Web profile could not be loaded from Rust core (get_web_profile) — 3D export is disabled to avoid corrupting ratios.'
    );
    render();
    return;
  }
  const isLedOut = mode === 'ledstudio' && state.analysis.isLedstudio;
  const outExt = isLedOut ? 'ledstudio' : 'glb';
  const outPath =
    opts?.reuseOutputPath ??
    (await save({
      title: isLedOut
        ? t(state.lang, 'Lưu dự án .ledstudio đã tối ưu', 'Save Optimized .ledstudio Project')
        : t(state.lang, 'Lưu GLB đã tối ưu', 'Save Optimized GLB'),
      defaultPath: defaultOutPath(state.inputPath, outExt),
      filters: isLedOut
        ? [{ name: 'ALPHA LED Studio (.ledstudio)', extensions: ['ledstudio'] }]
        : [{ name: 'glTF Binary (.glb)', extensions: ['glb'] }],
    }));
  if (!outPath) return;
  if (state.busy || state.updating) return;
  const updDlg = getUpdateDialog();
  if (updDlg?.open) updDlg.close();

  state.busy = true;
  state.errorMsg = '';
  state.result = null;
  state.dropPickerOpen = false;
  state.selectedDropMeshes.clear();
  state.lastOutputPath = outPath;
  state.lastOutputMode = mode;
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
    const maxTexSize = resolveMaxTexSize();
    const stripTextures = state.texMode === 'strip';
    const defaultLocksIntact = matchesDefaultAutoLocks(state.analysis, state.lockedMeshes);
    const lockedMeshes = defaultLocksIntact ? [] : Array.from(state.lockedMeshes);
    const useAutoLocks = defaultLocksIntact ? (state.webProfile?.useAutoLocks ?? true) : false;

    const report = await invoke<OptimizationReport>('optimize_stage', {
      req: {
        inputPath: state.inputPath,
        outputPath: outPath,
        ratio: state.ratioPct / 100,
        maxTexSize,
        webpQuality: state.webProfile?.webpQuality,
        stripTextures,
        mergeStaticByMaterial: state.mergeStatic,
        preserveInstances: state.preserveInstances,
        instanceMinCount: state.webProfile?.instanceMinCount,
        fitWebBudget: state.fitWebBudget,
        exportCompat: state.exportCompat,
        shapeFirst: Boolean(opts?.shapeFirst),
        dropMeshes: opts?.dropMeshes ?? [],
        lockedMeshes,
        useAutoLocks,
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
                targetSizeMb: null,
                hwAccel: state.videoHwAccel,
                ffmpegDir: null,
              }
            : null,
      },
      onProgress,
    });
    state.result = report;
    recordRecentJob({
      fileName: state.analysis.fileName,
      kind: report.outputKind === 'ledstudio' ? 'ledstudio' : 'glb',
      beforeBytes: report.inputBytes,
      afterBytes: report.outputBytes,
      savingsPct: report.byteSavingsPct,
      timestamp: Date.now(),
    });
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

function isUpdateDialogLocked(): boolean {
  return state.updating && state.updateDialogMode === 'progress';
}

function updatePhaseLabel(L: Lang, phase: UpdatePhase): string {
  switch (phase) {
    case 'connecting':
      return t(L, 'Đang kết nối máy chủ cập nhật...', 'Connecting to update server...');
    case 'downloading':
      return t(L, 'Đang tải gói cập nhật...', 'Downloading update package...');
    case 'verifying':
      return t(L, 'Đang kiểm tra toàn vẹn SHA-256...', 'Verifying SHA-256 integrity...');
    case 'extracting':
      return t(L, 'Đang giải nén bản cập nhật...', 'Extracting update package...');
    case 'applying':
      return t(L, 'Đang cài đặt và khởi động lại ứng dụng...', 'Installing and restarting app...');
  }
}

function updateUpdateDialogProgressDomOnly() {
  const dialog = getUpdateDialog();
  if (!dialog || state.updateDialogMode !== 'progress') return;
  const L = state.lang;
  const phase = state.updatePhase;
  const downloaded = state.updateDownloaded;
  const total = state.updateTotal;

  const phaseEl = document.getElementById('updateProgressPhase');
  const pctEl = document.getElementById('updateProgressPct');
  const bar = document.getElementById('updateProgressBar') as HTMLProgressElement | null;
  const bytesEl = document.getElementById('updateProgressBytes');
  const cancelBtn = document.getElementById('updateCancelBtn') as HTMLButtonElement | null;

  if (phaseEl) {
    phaseEl.textContent =
      state.updateCancelling && phase !== 'applying'
        ? t(L, 'Đang hủy tải bản cập nhật...', 'Cancelling update download...')
        : updatePhaseLabel(L, phase);
  }

  if (phase === 'downloading' && total > 0) {
    const pct = Math.min(100, Math.round((downloaded / total) * 100));
    if (bar) bar.value = pct;
    if (pctEl) pctEl.textContent = `${pct}%`;
    if (bytesEl) bytesEl.textContent = `${formatBytes(downloaded)} / ${formatBytes(total)}`;
  } else if (phase === 'applying') {
    if (bar) bar.value = 100;
    if (pctEl) pctEl.textContent = '100%';
    if (bytesEl) bytesEl.textContent = total > 0 ? formatBytes(total) : '';
  } else {
    if (bar) bar.removeAttribute('value');
    if (pctEl) pctEl.textContent = '';
    if (bytesEl) bytesEl.textContent = total > 0 ? formatBytes(total) : '';
  }

  if (cancelBtn) {
    if (phase === 'applying') {
      cancelBtn.hidden = true;
      cancelBtn.disabled = true;
    } else {
      cancelBtn.hidden = false;
      cancelBtn.disabled = state.updateCancelling;
      cancelBtn.textContent = state.updateCancelling
        ? t(L, 'Đang hủy...', 'Cancelling...')
        : t(L, 'Hủy tải', 'Cancel');
    }
  }
}

let pendingManualUpgradeFrom: string | null | undefined = undefined;
let whatsNewVisibilityWired = false;

function initPostUpdateTracking(currentVersion: string): void {
  if (!parseSemver(currentVersion)) return;
  const pending = loadPendingPostUpdate();
  const lastSeen = loadLastSeenVersion();
  const bundledNotes = extractVersionChangelog(changelogRaw, currentVersion);

  if (pending) {
    const cmpFrom = compareSemver(currentVersion, pending.fromVersion);
    if (cmpFrom !== null && cmpFrom > 0) {
      const resolvedNotes =
        bundledNotes ||
        (compareSemver(currentVersion, pending.toVersion) === 0 ? pending.notes : '');
      if (resolvedNotes.trim() || compareSemver(currentVersion, pending.toVersion) === 0) {
        state.whatsNew = {
          version: currentVersion,
          fromVersion: pending.fromVersion,
          notes: resolvedNotes,
        };
        if (!resolvedNotes.trim()) {
          pendingManualUpgradeFrom = pending.fromVersion;
        }
        return;
      }
      // Upgraded beyond the originally recorded target version without bundled notes; fetch from manifest.
      clearPendingPostUpdate();
      pendingManualUpgradeFrom = pending.fromVersion;
      return;
    }
    // Apply failed and relaunched the previous version (or stale record): never show What's New.
    clearPendingPostUpdate();
  }

  if (lastSeen === null) {
    if (hasExistingUserState()) {
      if (bundledNotes) {
        state.whatsNew = {
          version: currentVersion,
          fromVersion: null,
          notes: bundledNotes,
        };
      } else {
        pendingManualUpgradeFrom = null;
      }
    } else {
      saveLastSeenVersion(currentVersion);
    }
    return;
  }

  const cmp = compareSemver(currentVersion, lastSeen);
  if (cmp !== null && cmp > 0) {
    if (bundledNotes) {
      state.whatsNew = {
        version: currentVersion,
        fromVersion: lastSeen,
        notes: bundledNotes,
      };
    } else {
      pendingManualUpgradeFrom = lastSeen;
    }
  } else if (cmp === null || cmp < 0) {
    saveLastSeenVersion(currentVersion);
  }
}

function syncUpdateDialog() {
  const dialog = getUpdateDialog();
  if (!supportsNativeDialog(dialog)) return;
  const L = state.lang;
  const mode = state.updateDialogMode;

  if (mode === 'whats-new') {
    const info = state.whatsNew;
    if (!info) return;
    const notes = info.notes.trim();
    dialog.setAttribute('closedby', 'any');
    dialog.dataset.renderedLang = L;
    dialog.dataset.renderedVersion = info.version;
    dialog.dataset.renderedMode = mode;

    const showFrom =
      Boolean(info.fromVersion) &&
      compareSemver(info.version, info.fromVersion!) !== 0;
    const versionsHtml = showFrom
      ? `
        <div class="update-dialog-versions tabular">
          <span class="version-badge">v${esc(info.fromVersion)}</span>
          <span class="update-dialog-arrow" aria-hidden="true">→</span>
          <span class="version-badge is-success">v${esc(info.version)}</span>
        </div>
      `
      : `
        <div class="update-dialog-versions tabular">
          <span class="version-badge is-success">v${esc(info.version)}</span>
        </div>
      `;

    dialog.innerHTML = `
      <div class="update-dialog-form">
        <div class="update-dialog-head">
          <div class="update-dialog-icon is-success" aria-hidden="true">${ICONS.sparkles}</div>
          <div class="update-dialog-title-wrap">
            <h1 id="updateDialogTitle" class="update-dialog-title">${esc(
              t(L, 'Đã cập nhật lên phiên bản mới', 'Updated to New Version')
            )}</h1>
            ${versionsHtml}
          </div>
        </div>
        <p id="updateDialogDesc" class="update-dialog-desc">${esc(
          notes
            ? t(
                L,
                'ALPHA Mesh Optimizer đã được cập nhật thành công. Nội dung thay đổi trong phiên bản này:',
                'ALPHA Mesh Optimizer has been updated successfully. Here is what changed in this version:'
              )
            : t(
                L,
                'ALPHA Mesh Optimizer đã được cập nhật thành công lên phiên bản mới nhất.',
                'ALPHA Mesh Optimizer has been updated successfully to the latest version.'
              )
        )}</p>
        ${
          notes
            ? `<div class="update-dialog-notes is-whats-new" tabindex="0" role="region" aria-label="${esc(
                t(L, 'Nội dung cập nhật', 'Release notes')
              )}">${renderReleaseNotesHtml(notes, L)}</div>`
            : ''
        }
        <div class="update-dialog-actions">
          <button type="button" class="btn primary" data-update-action="close" autofocus>${esc(
            t(L, 'Đã hiểu', 'Got it')
          )}</button>
        </div>
      </div>
    `;
    return;
  }

  const u = state.update;
  if (!u) return;
  const notes = u.notes.trim();
  const selfUpdate = u.canSelfUpdate !== false;

  dialog.setAttribute('closedby', isUpdateDialogLocked() ? 'none' : 'any');
  dialog.dataset.renderedLang = L;
  dialog.dataset.renderedVersion = u.latest;
  dialog.dataset.renderedMode = mode;

  const versionsHtml = `
    <div class="update-dialog-versions tabular">
      <span class="version-badge">v${esc(u.current)}</span>
      <span class="update-dialog-arrow" aria-hidden="true">→</span>
      <span class="version-badge is-new">v${esc(u.latest)}</span>
    </div>
  `;

  if (mode === 'progress') {
    dialog.innerHTML = `
      <div class="update-dialog-form">
        <div class="update-dialog-head">
          <div class="update-dialog-icon" aria-hidden="true">${ICONS.download}</div>
          <div class="update-dialog-title-wrap">
            <h1 id="updateDialogTitle" class="update-dialog-title">${esc(
              t(L, 'Đang cập nhật phiên bản mới', 'Updating to New Version')
            )}</h1>
            ${versionsHtml}
          </div>
        </div>
        <p id="updateDialogDesc" class="update-dialog-desc">${esc(
          t(
            L,
            'Vui lòng không đóng ứng dụng. Sau khi tải và kiểm tra SHA-256 hoàn tất, ứng dụng sẽ tự động cài đặt và khởi động lại.',
            'Please keep the app open. After downloading and verifying SHA-256 integrity, the app will install and restart automatically.'
          )
        )}</p>
        <div class="update-progress-wrap">
          <div class="update-progress-head">
            <label for="updateProgressBar" id="updateProgressPhase" class="update-progress-phase" role="status" aria-live="polite"></label>
            <span id="updateProgressPct" class="update-progress-pct tabular"></span>
          </div>
          <progress id="updateProgressBar" class="update-progress-bar" max="100"></progress>
          <div id="updateProgressBytes" class="update-progress-bytes tabular"></div>
        </div>
        <div class="update-dialog-actions">
          <button id="updateCancelBtn" type="button" class="btn" data-update-action="cancel">${esc(
            t(L, 'Hủy tải', 'Cancel')
          )}</button>
        </div>
      </div>
    `;
    updateUpdateDialogProgressDomOnly();
    return;
  }

  if (mode === 'error') {
    dialog.innerHTML = `
      <div class="update-dialog-form">
        <div class="update-dialog-head">
          <div class="update-dialog-icon is-error" aria-hidden="true">${ICONS.errCircle}</div>
          <div class="update-dialog-title-wrap">
            <h1 id="updateDialogTitle" class="update-dialog-title">${esc(
              t(L, 'Cập nhật không thành công', 'Update Failed')
            )}</h1>
            ${versionsHtml}
          </div>
        </div>
        <div id="updateDialogDesc" class="update-dialog-error" role="alert">${esc(
          state.updateError
        )}</div>
        <div class="update-dialog-actions">
          <button type="button" class="btn" data-update-action="close" autofocus>${esc(
            t(L, 'Đóng', 'Close')
          )}</button>
          <button type="button" class="btn primary" data-update-action="retry">${ICONS.download}<span>${esc(
            t(L, 'Thử lại', 'Retry')
          )}</span></button>
        </div>
      </div>
    `;
    return;
  }

  dialog.innerHTML = `
    <div class="update-dialog-form">
      <div class="update-dialog-head">
        <div class="update-dialog-icon" aria-hidden="true">${ICONS.download}</div>
        <div class="update-dialog-title-wrap">
          <h1 id="updateDialogTitle" class="update-dialog-title">${esc(
            t(L, 'Đã có phiên bản mới', 'New Version Available')
          )}</h1>
          ${versionsHtml}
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
            )}">${renderReleaseNotesHtml(notes, L)}</div>`
          : ''
      }
      <div class="update-dialog-actions">
        <button type="button" class="btn" data-update-action="later" autofocus>${esc(
          t(L, 'Để sau', 'Later')
        )}</button>
        <button type="button" class="btn primary" data-update-action="start">${ICONS.download}<span>${esc(
          selfUpdate
            ? t(L, 'Cập nhật ngay', 'Update Now')
            : t(L, 'Tải bản mới', 'Download Update')
        )}</span></button>
      </div>
    </div>
  `;
}

function openUpdateDialog() {
  const dialog = getUpdateDialog();
  if (!state.update || state.busy || state.batchRunning || state.updating) return;
  closeOnboardingTour(false);
  if (!supportsNativeDialog(dialog)) {
    void installUpdate();
    return;
  }
  state.updateDialogMode = 'confirm';
  state.updateError = '';
  state.updateDialogOpen = true;
  syncUpdateDialog();
  if (!dialog.open) {
    dialog.showModal();
  }
}

function maybeShowWhatsNewDialog() {
  const dialog = getUpdateDialog();
  if (
    !supportsNativeDialog(dialog) ||
    !state.whatsNew ||
    state.whatsNewShown ||
    state.updateDialogOpen ||
    dialog.open ||
    state.busy ||
    state.batchRunning ||
    state.updating ||
    state.passwordPrompt
  ) {
    return;
  }
  if (document.hidden) {
    if (!whatsNewVisibilityWired) {
      whatsNewVisibilityWired = true;
      const onVisible = () => {
        if (document.hidden) return;
        document.removeEventListener('visibilitychange', onVisible);
        whatsNewVisibilityWired = false;
        maybeShowWhatsNewDialog();
      };
      document.addEventListener('visibilitychange', onVisible);
    }
    return;
  }
  state.whatsNewShown = true;
  saveLastSeenVersion(state.whatsNew.version);
  clearPendingPostUpdate();
  closeOnboardingTour(false);
  state.updateDialogMode = 'whats-new';
  state.updateError = '';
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
    state.updateDialogOpen ||
    dialog.open ||
    state.busy ||
    state.batchRunning ||
    state.updating ||
    state.passwordPrompt
  ) {
    return;
  }
  if (state.update && !state.updateDialogAutoShown) {
    state.updateDialogAutoShown = true;
    openUpdateDialog();
    return;
  }
  maybeShowWhatsNewDialog();
}

function wireUpdateDialog() {
  const dialog = getUpdateDialog();
  if (!supportsNativeDialog(dialog)) return;

  dialog.addEventListener('cancel', (ev) => {
    if (isUpdateDialogLocked()) {
      ev.preventDefault();
    }
  });

  dialog.addEventListener('close', () => {
    if (isUpdateDialogLocked()) {
      queueMicrotask(() => {
        if (isUpdateDialogLocked() && !dialog.open) {
          dialog.showModal();
        }
      });
      return;
    }
    dialog.returnValue = '';
    const closedMode = state.updateDialogMode;
    state.updateDialogOpen = false;
    state.updateDialogMode = 'confirm';
    state.updateError = '';
    if (closedMode === 'whats-new') {
      state.whatsNew = null;
    }
  });

  dialog.addEventListener('click', (ev) => {
    const btn = (ev.target as HTMLElement | null)?.closest<HTMLButtonElement>('[data-update-action]');
    if (!btn) return;
    const action = btn.dataset.updateAction;
    if (action === 'later' || action === 'close') {
      if (!isUpdateDialogLocked()) {
        dialog.close();
      }
    } else if (action === 'start' || action === 'retry') {
      if (state.update?.canSelfUpdate === false) {
        dialog.close();
      }
      void installUpdate();
    } else if (action === 'cancel') {
      void cancelUpdateDownload();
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
      pressedOutside =
        !isUpdateDialogLocked() && ev.isPrimary && ev.button === 0 && isOutside(ev);
    });
    dialog.addEventListener('pointerup', (ev) => {
      if (
        !isUpdateDialogLocked() &&
        pressedOutside &&
        ev.isPrimary &&
        ev.button === 0 &&
        isOutside(ev)
      ) {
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
  if (state.batchQueue.length > 0) {
    return `
      <section id="dropZone" class="dropzone is-loaded is-batch ${state.isDragging ? 'is-drag' : ''}">
        <div class="file-strip-main">
          <div class="file-strip-icon tone-indigo">${ICONS.list}</div>
          <div class="file-strip-meta">
            <div class="file-strip-title">
              <strong>${esc(t(L, `Hàng đợi nén hàng loạt`, `Batch Optimization Queue`))}</strong>
              <span class="size-pill tabular">${esc(t(L, `${state.batchQueue.length} tệp`, `${state.batchQueue.length} file(s)`))}</span>
            </div>
            <div class="file-strip-path">${esc(t(L, 'Kéo thả thêm nhiều file 3D hoặc Video vào đây để nối tiếp vào hàng đợi.', 'Drop more 3D models or Videos here to append them to the queue.'))}</div>
          </div>
        </div>
        <div class="file-strip-actions">
          <button id="addBatchBtn" type="button" class="btn small" ${state.batchRunning || state.busy ? 'disabled' : ''}>${ICONS.plus}<span>${esc(t(L, 'Thêm file...', 'Add Files...'))}</span></button>
          <button id="exitBatchBtn" type="button" class="btn small" ${state.batchRunning || state.busy ? 'disabled' : ''}>${ICONS.folderOpen}<span>${esc(t(L, 'Về màn chính', 'Back Home'))}</span></button>
        </div>
      </section>
    `;
  }

  if (!a && !v) {
    return `
      <section id="dropZone" class="dropzone is-empty ${state.isDragging ? 'is-drag' : ''}">
        <div class="hero-emblem">${ICONS.upload}</div>
        <div class="hero-copy">
          <h2>${esc(t(L, 'Kéo thả 1 hoặc nhiều file 3D, .ledstudio, Video vào đây', 'Drop one or more 3D models, .ledstudio projects, or Videos'))}</h2>
          <p>${esc(t(L, 'Xử lý 100% trên máy: nén nhẹ Video chuẩn WebGL2 (< 25 MB), giảm lưới 3D Meshopt và tự bảo vệ mặt LED.', '100% local processing: compact WebGL2 videos (< 25 MB), Meshopt 3D decimation, and automatic LED face protection.'))}</p>
        </div>
        <div class="hero-actions">
          <div class="hero-btn-row">
            <button id="openBtn" type="button" class="btn primary" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.folderOpen}<span>${esc(t(L, 'Chọn File 3D / Video...', 'Open 3D / Video File...'))}</span></button>
            <button id="openBatchBtn" type="button" class="btn" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.list}<span>${esc(t(L, 'Nén nhiều file (Hàng đợi)...', 'Batch Queue...'))}</span></button>
          </div>
          <div class="format-chips">
            <span class="format-chip tone-info">.GLB · .FBX · .OBJ</span>
            <span class="format-chip tone-warn">.LEDSTUDIO</span>
            <span class="format-chip tone-indigo">.MP4 · .MOV · .MKV · .M2TS</span>
          </div>
        </div>
      </section>
    `;
  }

  if (v) {
    const safeThumb =
      v.thumbnailDataUrl && /^data:image\/jpeg;base64,[A-Za-z0-9+/=]+$/.test(v.thumbnailDataUrl)
        ? v.thumbnailDataUrl
        : null;
    return `
      <section id="dropZone" class="dropzone is-loaded ${state.isDragging ? 'is-drag' : ''}">
        <div class="file-strip-main">
          ${
            safeThumb
              ? `<div class="file-strip-thumb-wrap"><img class="file-strip-thumb" src="${esc(safeThumb)}" width="112" height="63" alt="${esc(v.fileName)}" /></div>`
              : `<div class="file-strip-icon tone-indigo">${ICONS.film}</div>`
          }
          <div class="file-strip-meta">
            <div class="file-strip-title">
              <strong title="${esc(v.fileName)}">${esc(v.fileName)}</strong>
              <span class="size-pill tabular">${esc(formatBytes(v.fileBytes))}</span>
              <span class="rec-badge tabular">${esc(`${v.info.width}×${v.info.height} · ${formatDuration(v.info.durationSecs)}`)}</span>
              ${
                v.info.alphaStamped
                  ? `<span class="web-ready-pill">${esc(t(L, 'Đã tối ưu WebGL2', 'WebGL2 Ready'))}</span>`
                  : ''
              }
            </div>
            <div class="file-strip-path mono" title="${esc(state.inputPath)}">${esc(state.inputPath)}</div>
          </div>
        </div>
        <div class="file-strip-actions">
          <button id="openBatchBtn" type="button" class="btn small" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.list}<span>${esc(t(L, 'Hàng đợi', 'Batch'))}</span></button>
          <button id="openBtn" type="button" class="btn" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.folderOpen}<span>${esc(t(L, 'Đổi File...', 'Change File...'))}</span></button>
        </div>
      </section>
    `;
  }

  const stage = a!;
  return `
    <section id="dropZone" class="dropzone is-loaded ${state.isDragging ? 'is-drag' : ''}">
      <div class="file-strip-main">
        <div class="file-strip-icon ${stage.isLedstudio ? 'tone-warn' : 'tone-info'}">${stage.isLedstudio ? ICONS.shield : ICONS.cube}</div>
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
        <button id="openBatchBtn" type="button" class="btn small" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.list}<span>${esc(t(L, 'Hàng đợi', 'Batch'))}</span></button>
        <button id="openBtn" type="button" class="btn" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.folderOpen}<span>${esc(t(L, 'Đổi File...', 'Change File...'))}</span></button>
      </div>
    </section>
  `;
}

function formatHwEncoderLabel(L: Lang): { text: string; ok: boolean } {
  if (!state.ffmpegChecked) {
    return { text: t(L, 'Đang dò...', 'Probing...'), ok: false };
  }
  if (!hasFfmpegAvailable()) {
    return { text: t(L, 'Chưa khả dụng', 'Unavailable'), ok: false };
  }
  const hw = state.ffmpeg?.hwAccel;
  if (hw?.available) {
    const encoders = (hw.encoders ?? [])
      .map((enc) => {
        if (/nvenc/i.test(enc)) return 'NVENC';
        if (/qsv/i.test(enc)) return 'QSV';
        if (/amf/i.test(enc)) return 'AMF';
        if (/videotoolbox/i.test(enc)) return 'VideoToolbox';
        return enc;
      })
      .filter((v, i, arr) => arr.indexOf(v) === i);
    const label = encoders.length > 0 ? encoders.slice(0, 2).join(' / ') : (hw.vendor || 'GPU HW');
    return { text: label, ok: true };
  }
  return { text: 'CPU H.264', ok: true };
}

function renderBridgeDiagramSvg(L: Lang, running: boolean, port: number): string {
  const linkColor = running ? 'var(--ok)' : 'var(--accent)';
  const nodeWebTitle = esc(t(L, 'Alpha LED Studio', 'Alpha LED Studio'));
  const nodeWebSub = esc(t(L, 'Trình duyệt WebGL2', 'WebGL2 Browser'));
  const nodeMidTitle = esc(t(L, 'Local Bridge', 'Local Bridge'));
  const nodeMidSub = esc(`127.0.0.1:${port}`);
  const nodeMidTag = esc(t(L, '100% cục bộ', '100% local'));
  const nodeAppTitle = esc(t(L, 'ALPHA Optimizer', 'ALPHA Optimizer'));
  const nodeAppSub = esc('Rust + FFmpeg');

  return `
    <div class="bridge-diagram" aria-label="${esc(t(L, 'Sơ đồ kết nối Alpha LED Studio Web với Local Bridge và ALPHA Mesh Optimizer', 'Connection diagram between Alpha LED Studio Web, Local Bridge, and ALPHA Mesh Optimizer'))}">
      <svg viewBox="0 0 540 104" role="img" aria-hidden="true">
        <defs>
          <marker id="bdArrow" viewBox="0 0 8 8" refX="6.5" refY="4" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
            <path d="M1 1.5L6.5 4L1 6.5" fill="none" stroke="${linkColor}" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" />
          </marker>
        </defs>

        <line x1="164" y1="52" x2="196" y2="52" stroke="${linkColor}" stroke-width="1.8" stroke-dasharray="4 3" marker-start="url(#bdArrow)" marker-end="url(#bdArrow)" />
        <line x1="344" y1="52" x2="376" y2="52" stroke="${linkColor}" stroke-width="1.8" stroke-dasharray="4 3" marker-start="url(#bdArrow)" marker-end="url(#bdArrow)" />

        <rect x="8" y="16" width="152" height="72" rx="10" fill="var(--bg-subtle)" stroke="var(--border-default)" stroke-width="1.2" />
        <text x="84" y="45" text-anchor="middle" fill="var(--text-primary)" font-size="12.5" font-weight="600">${nodeWebTitle}</text>
        <text x="84" y="65" text-anchor="middle" fill="var(--text-tertiary)" font-size="11">${nodeWebSub}</text>

        <rect x="200" y="12" width="140" height="80" rx="11" fill="${running ? 'var(--ok-soft)' : 'var(--accent-soft)'}" stroke="${running ? 'var(--ok-border)' : 'var(--accent-border)'}" stroke-width="1.4" />
        <circle cx="222" cy="34" r="4" fill="${running ? 'var(--ok)' : 'var(--text-tertiary)'}" />
        <text x="276" y="38" text-anchor="middle" fill="var(--text-primary)" font-size="12.5" font-weight="600">${nodeMidTitle}</text>
        <text x="270" y="57" text-anchor="middle" fill="${running ? 'var(--ok-text)' : 'var(--accent)'}" font-size="11.5" font-weight="600" font-family="var(--font-mono)">${nodeMidSub}</text>
        <text x="270" y="75" text-anchor="middle" fill="var(--text-secondary)" font-size="10.5">${nodeMidTag}</text>

        <rect x="380" y="16" width="152" height="72" rx="10" fill="var(--bg-subtle)" stroke="var(--border-default)" stroke-width="1.2" />
        <text x="456" y="45" text-anchor="middle" fill="var(--text-primary)" font-size="12.5" font-weight="600">${nodeAppTitle}</text>
        <text x="456" y="65" text-anchor="middle" fill="var(--text-tertiary)" font-size="11">${nodeAppSub}</text>
      </svg>
    </div>
  `;
}

function renderEmptyHomeExtrasHtml(L: Lang): string {
  const bridgeRunning = Boolean(state.bridge?.running);
  const bridgePort = state.bridge?.port ?? 47821;
  const cpuText = state.caps?.cpuThreads
    ? t(L, `${state.caps.cpuThreads} luồng`, `${state.caps.cpuThreads} threads`)
    : '—';
  const ffmpegOk = hasFfmpegAvailable();
  const ffmpegText = !state.ffmpegChecked
    ? t(L, 'Đang kiểm tra...', 'Checking...')
    : ffmpegOk
      ? state.ffmpeg?.source === 'bundled'
        ? t(L, 'Tích hợp sẵn', 'Bundled')
        : t(L, 'Sẵn sàng', 'Ready')
      : t(L, 'Chưa phát hiện', 'Not found');
  const gpu = formatHwEncoderLabel(L);
  const trayOk = Boolean(state.autostart?.supported && state.autostart.enabled);
  const trayText = state.autostart?.supported
    ? state.autostart.enabled
      ? t(L, 'Bật (System Tray)', 'On (System Tray)')
      : t(L, 'Tắt', 'Off')
    : t(L, 'Khay hệ thống', 'System Tray');

  const recentJobs = state.recentJobs;

  return `
    <section class="home-grid" aria-label="${esc(t(L, 'Hướng dẫn kết nối & định dạng hỗ trợ', 'Web Bridge connection and supported formats'))}">
      <article class="panel home-card home-bridge-card">
        <div class="panel-head">
          <div class="panel-title">
            ${ICONS.plug}
            <h2>${esc(t(L, 'Kết nối với Alpha LED Studio Web', 'Connect with Alpha LED Studio Web'))}</h2>
          </div>
          <span class="home-bridge-badge tabular ${bridgeRunning ? 'is-on' : 'is-off'}">
            <span class="bridge-dot" aria-hidden="true"></span>
            ${esc(
              bridgeRunning
                ? t(L, `Đang sẵn sàng :${bridgePort}`, `Ready :${bridgePort}`)
                : t(L, 'Đang tắt — bấm bật để nối Web', 'Off — enable to connect Web')
            )}
          </span>
        </div>

        ${renderBridgeDiagramSvg(L, bridgeRunning, bridgePort)}

        <ol class="home-steps">
          <li>
            <span class="home-step-num tabular">1</span>
            <span>${esc(t(L, `Web Bridge tự bật sẵn trên cổng cục bộ 127.0.0.1:${bridgePort} — mọi tệp 3D & video xử lý 100% trên máy bạn.`, `Web Bridge starts automatically on 127.0.0.1:${bridgePort} — all 3D models & videos stay 100% local.`))}</span>
          </li>
          <li>
            <span class="home-step-num tabular">2</span>
            <span>${esc(t(L, 'Bấm "Mở Alpha LED Studio Web" để vào sân khấu 3D và tự động nhận diện Local Bridge.', 'Click "Open Alpha LED Studio Web" to launch the 3D stage and pair Local Bridge automatically.'))}</span>
          </li>
          <li>
            <span class="home-step-num tabular">3</span>
            <span>${esc(t(L, 'Kéo thả file .FBX, .GLB nặng hoặc Video 4K vào Web — app tự nén và nạp thẳng lên màn hình LED.', 'Drop heavy .FBX/.GLB models or 4K videos in Web — the app optimizes and loads them straight onto LED walls.'))}</span>
          </li>
        </ol>

        <p class="home-bridge-note">${esc(t(L, 'Mẹo: Lần đầu kết nối từ Chrome/Edge/Brave, bấm Cho phép (Local Network Access). Đóng cửa sổ × sẽ thu gọn xuống khay hệ thống để giữ Web Bridge luôn sống.', 'Tip: On first connect in Chrome/Edge/Brave, click Allow (Local Network Access). Closing the window × minimizes to System Tray to keep Web Bridge alive.'))}</p>

        <div class="home-cta-row">
          <button id="homeOpenWebBtn" type="button" class="btn primary small">${ICONS.externalLink}<span>${esc(t(L, 'Mở Alpha LED Studio Web', 'Open Alpha LED Studio Web'))}</span></button>
          <button id="homeStartTourBtn" type="button" class="btn small">${ICONS.helpCircle}<span>${esc(t(L, 'Xem hướng dẫn (Tour)', 'Quick Tour'))}</span></button>
          ${
            !bridgeRunning
              ? `<button id="homeStartBridgeBtn" type="button" class="btn small" ${state.bridgeBusy ? 'disabled' : ''}><span>${esc(t(L, 'Bật Web Bridge', 'Enable Web Bridge'))}</span></button>`
              : ''
          }
        </div>
      </article>

      <article class="panel home-card home-guide-card">
        <div class="panel-head">
          <div class="panel-title">
            ${ICONS.layers}
            <h2>${esc(t(L, 'Sổ tay định dạng & Phần cứng máy', 'Format Guide & Local Readiness'))}</h2>
          </div>
        </div>

        <ul class="format-guide-list">
          <li class="format-guide-item">
            <div class="format-guide-icon tone-info">${ICONS.cube}</div>
            <div class="format-guide-copy">
              <div class="format-guide-head"><span class="format-chip tone-info">.FBX · .GLB · .OBJ</span></div>
              <p>${esc(t(L, 'Giảm lưới Meshopt + nén texture WebP, tự khóa mặt phẳng màn LED để không vỡ UV.', 'Meshopt decimation + WebP textures, auto-locking planar LED faces to protect UVs.'))}</p>
            </div>
          </li>
          <li class="format-guide-item">
            <div class="format-guide-icon tone-warn">${ICONS.shield}</div>
            <div class="format-guide-copy">
              <div class="format-guide-head"><span class="format-chip tone-warn">.LEDSTUDIO</span></div>
              <p>${esc(t(L, 'Tối ưu trọn bộ sân khấu, nhân vật 3D & video nhúng (hỗ trợ tệp mã hóa AES-256).', 'Repacks stage, custom characters & embedded videos (supports AES-256 encrypted projects).'))}</p>
            </div>
          </li>
          <li class="format-guide-item">
            <div class="format-guide-icon tone-indigo">${ICONS.film}</div>
            <div class="format-guide-copy">
              <div class="format-guide-head"><span class="format-chip tone-indigo">.MP4 · .MOV · .MKV · .M2TS</span></div>
              <p>${esc(t(L, 'Hạ 4K/60fps về 1080p–360p hoặc ép đúng < 25 MB chuẩn WebGL2, tự giữ crop LED.', 'Downscales 4K/60fps to 1080p–360p or targets < 25 MB for WebGL2, preserving LED crops.'))}</p>
            </div>
          </li>
          <li class="format-guide-item is-note">
            <div class="format-guide-icon tone-slate">${ICONS.sliders}</div>
            <div class="format-guide-copy">
              <div class="format-guide-head">
                <span class="format-chip tone-slate">.SKP</span>
                <span class="format-subtag">${esc(t(L, 'SketchUp', 'SketchUp'))}</span>
              </div>
              <p>${esc(t(L, 'Export sang .FBX hoặc .GLB từ SketchUp trước khi thả vào đây.', 'Export to .FBX or .GLB inside SketchUp before dropping here.'))}</p>
            </div>
          </li>
        </ul>

        <div class="hw-readiness-section">
          <div class="hw-readiness-title">${ICONS.cpu}<span>${esc(t(L, 'Sẵn sàng phần cứng cục bộ', 'Local Hardware Readiness'))}</span></div>
          <div class="hw-readiness-grid tabular">
            <div class="hw-cell tone-info">
              <div class="hw-cell-head"><span class="hw-icon-badge tone-info">${ICONS.cpu}</span><small>CPU</small></div>
              <strong>${esc(cpuText)}</strong>
            </div>
            <div class="hw-cell ${ffmpegOk ? 'tone-ok' : 'tone-warn'}">
              <div class="hw-cell-head"><span class="hw-icon-badge ${ffmpegOk ? 'tone-ok' : 'tone-warn'}">${ICONS.film}</span><small>FFmpeg</small></div>
              <strong>${esc(ffmpegText)}</strong>
            </div>
            <div class="hw-cell ${gpu.ok ? 'tone-ok' : 'tone-slate'}">
              <div class="hw-cell-head"><span class="hw-icon-badge ${gpu.ok ? 'tone-ok' : 'tone-slate'}">${ICONS.zap}</span><small>${esc(t(L, 'GPU Video', 'GPU Video'))}</small></div>
              <strong>${esc(gpu.text)}</strong>
            </div>
            <div class="hw-cell ${trayOk ? 'tone-ok' : 'tone-slate'}">
              <div class="hw-cell-head"><span class="hw-icon-badge ${trayOk ? 'tone-ok' : 'tone-slate'}">${ICONS.power}</span><small>${esc(t(L, 'Chạy nền', 'Background'))}</small></div>
              <strong>${esc(trayText)}</strong>
            </div>
          </div>
        </div>

        ${
          recentJobs.length > 0
            ? `<div class="recent-jobs-section">
                <div class="hw-readiness-title"><span>${esc(t(L, 'Tối ưu gần đây', 'Recent Optimizations'))}</span></div>
                <ul class="recent-jobs-list tabular">
                  ${recentJobs
                    .map(
                      (job) => `<li class="recent-job-row">
                        <span class="recent-job-name" title="${esc(job.fileName)}">${esc(job.fileName)}</span>
                        <span class="recent-job-meta">${esc(formatBytes(job.beforeBytes))} → <b>${esc(formatBytes(job.afterBytes))}</b></span>
                        <span class="delta-badge">${job.savingsPct >= 0 ? `-${job.savingsPct}%` : `+${Math.abs(job.savingsPct)}%`}</span>
                      </li>`
                    )
                    .join('')}
                </ul>
              </div>`
            : ''
        }
      </article>
    </section>
  `;
}

type TileTone = 'ok' | 'warn' | 'err' | 'info' | 'indigo' | 'slate';

function isWarningConfigAdjustment(raw: string): boolean {
  return raw.startsWith('preserveInstances -> false');
}

function formatConfigAdjustment(L: Lang, raw: string): string {
  const ratioM = /^ratio ([\d.]+)% -> ([\d.]+)% \((fitWebBudget|clamped)\)$/.exec(raw);
  if (ratioM) {
    const why =
      ratioM[3] === 'fitWebBudget'
        ? t(L, 'theo ngân sách Web', 'for Web budget')
        : t(L, 'giới hạn an toàn', 'safety clamp');
    return t(
      L,
      `Tỷ lệ tam giác ${ratioM[1]}% → ${ratioM[2]}% (${why})`,
      `Triangle ratio ${ratioM[1]}% → ${ratioM[2]}% (${why})`
    );
  }
  const errM = /^targetError ([\d.]+) -> ([\d.]+) \((fitWebBudget|clamped)\)$/.exec(raw);
  if (errM) {
    const why =
      errM[3] === 'fitWebBudget'
        ? t(L, 'theo ngân sách Web', 'for Web budget')
        : t(L, 'giới hạn an toàn', 'safety clamp');
    return t(
      L,
      `Sai số QEM ${errM[1]} → ${errM[2]} (${why})`,
      `QEM error ${errM[1]} → ${errM[2]} (${why})`
    );
  }
  if (raw === 'mergeStaticByMaterial -> true (fitWebBudget)') {
    return t(
      L,
      'Tự bật gộp mesh tĩnh cùng vật liệu (theo ngân sách Web)',
      'Auto-enabled static mesh merge by material (for Web budget)'
    );
  }
  const texCapM = /^maxTexSize (\d+) -> (\d+)px \(fitWebBudget\)$/.exec(raw);
  if (texCapM) {
    return t(
      L,
      `Giới hạn texture ${texCapM[1]} → ${texCapM[2]}px (theo ngân sách Web)`,
      `Texture cap ${texCapM[1]} → ${texCapM[2]}px (for Web budget)`
    );
  }
  const texRetryM = /^textures -> (\d+)px @ ([\d.]+) \(fitWebBudget <= 30 MB \/ 128 MiB VRAM\)$/.exec(raw);
  if (texRetryM) {
    return t(
      L,
      `Hạ texture về ${texRetryM[1]}px @ ${texRetryM[2]} (giữ <= 30 MB / 128 MiB VRAM)`,
      `Downscaled textures to ${texRetryM[1]}px @ ${texRetryM[2]} (<= 30 MB / 128 MiB VRAM)`
    );
  }
  if (raw === 'exportCompat auto -> meshopt (> 30 MB Web budget)') {
    return t(
      L,
      'Chuyển định dạng từ tự động sang Meshopt (do vượt ngân sách Web 30 MB)',
      'Switched export format from Auto to Meshopt (> 30 MB Web budget)'
    );
  }
  if (raw === 'exportCompat -> meshopt (.ledstudio requires LumiStage Web format)') {
    return t(
      L,
      'Dùng định dạng Meshopt (.ledstudio yêu cầu chuẩn LumiStage Web)',
      'Used Meshopt format (.ledstudio requires LumiStage Web format)'
    );
  }
  if (raw.startsWith('preserveInstances -> false')) {
    return t(
      L,
      'Tắt giữ GPU instances vì tệp .ledstudio có tham chiếu sourceKey cần giữ chỉ số mesh cũ',
      'Disabled preserveInstances because .ledstudio contains sourceKey references requiring legacy mesh indices'
    );
  }
  const minInstM = /^instanceMinCount (\d+) -> (\d+) \(min 2\)$/.exec(raw);
  if (minInstM) {
    return t(
      L,
      `Ngưỡng lặp instance ${minInstM[1]} → ${minInstM[2]} (tối thiểu 2)`,
      `Instance threshold ${minInstM[1]} → ${minInstM[2]} (minimum 2)`
    );
  }
  return raw;
}

function formatReportWarning(L: Lang, raw: string): string {
  if (L === 'en') return raw;
  const floorMatch = /^Reached minimum simplification floor \((\d+) tris > (\d+) smooth target\); geometry may lose detail\.$/.exec(raw);
  if (floorMatch) {
    return `Đã giảm tới mức tối thiểu (${Number(floorMatch[1]).toLocaleString()} tam giác > ngưỡng mượt ${Number(floorMatch[2]).toLocaleString()}); hình có thể mất chi tiết.`;
  }
  return raw;
}

function buildPostExportAdvice(L: Lang, res: OptimizationReport, analysis: AnalysisReport | null): string {
  const eff = res.effectiveConfig;
  const fitOn = eff ? eff.fitWebBudget : state.fitWebBudget;
  const mergeOn = eff ? eff.mergeStaticByMaterial : state.mergeStatic;
  const instOn = eff ? eff.preserveInstances : state.preserveInstances;
  const hasRepeated = Boolean(
    analysis && (analysis.totalTris > analysis.uniqueTris || analysis.meshCount > analysis.uniqueMeshCount)
  );
  const enableSuggestions: string[] = [];
  if (!fitOn) {
    enableSuggestions.push(t(L, '"Đảm bảo chuẩn Web 1 lần"', '"Auto-Fit Web Budget (1-Pass)"'));
  }
  if (!mergeOn) {
    enableSuggestions.push(t(L, '"Gộp mesh tĩnh"', '"Merge static meshes"'));
  }
  if (!instOn && hasRepeated) {
    enableSuggestions.push(t(L, '"Giữ GPU instances"', '"Preserve GPU instances"'));
  }
  if (enableSuggestions.length > 0) {
    return t(
      L,
      `File đã được đóng dấu tối ưu để Web ưu tiên nạp trong vùng an toàn. Để mượt hơn, hãy bật ${enableSuggestions.join(' + ')} hoặc mở khóa bớt mesh.`,
      `File is stamped so Web allows import within safe WebGL2 limits. For better FPS, enable ${enableSuggestions.join(' + ')} or unlock extra meshes.`
    );
  }
  return t(
    L,
    'File đã được đóng dấu tối ưu để Web ưu tiên nạp trong vùng an toàn. Các tùy chọn chuẩn Web đã bật đủ — để nhẹ hơn nữa, hãy hạ tỷ lệ tam giác, giảm texture xuống 1024px hoặc mở khóa bớt mesh đang khóa.',
    'File is stamped so Web allows import within safe WebGL2 limits. Web-fit options are already enabled — to reduce further, lower the triangle ratio, cap textures at 1024px, or unlock locked meshes.'
  );
}

function renderStatTileHtml(opts: {
  icon: string;
  tone: TileTone;
  label: string;
  value: string;
  sub?: string;
  badge?: string;
}): string {
  return `
    <div class="stat-cell tone-${opts.tone}">
      <div class="stat-cell-top">
        <span class="tile-icon tone-${opts.tone}">${opts.icon}</span>
        ${opts.badge ? `<span class="tile-status tone-${opts.tone}">${esc(opts.badge)}</span>` : ''}
      </div>
      <small>${esc(opts.label)}</small>
      <b>${esc(opts.value)}</b>
      ${opts.sub ? `<div class="stat-cell-sub">${esc(opts.sub)}</div>` : ''}
    </div>
  `;
}

function renderVideoForecastBoxHtml(L: Lang, v: VideoAnalysisReport, forecast: VideoForecast): string {
  const barPct =
    v.fileBytes > 0 ? Math.min(100, Math.max(8, Math.round((forecast.estBytes / v.fileBytes) * 100))) : 50;
  return `
    <div class="forecast-box ${forecast.willLikelyBloat ? 'is-warn' : 'is-ok'}">
      <div class="forecast-head tabular">
        <div class="forecast-title">
          ${forecast.willLikelyBloat ? ICONS.warnTriangle : ICONS.hardDrive}
          <span>${esc(t(L, 'Dự kiến sau khi nén:', 'Estimated Output:'))}</span>
          <strong>${esc(`${formatBytes(v.fileBytes)} → ~${formatBytes(forecast.estBytes)}`)}</strong>
          <span class="delta-badge ${forecast.savingsPct < 5 ? 'is-warn' : ''}">${forecast.savingsPct >= 0 ? `-${forecast.savingsPct}%` : `+${Math.abs(forecast.savingsPct)}%`}</span>
        </div>
        <span class="forecast-sub tabular">${esc(t(L, `<= ${forecast.effectiveHeight}p · ~${forecast.effectiveKbps} kbps`, `<= ${forecast.effectiveHeight}p · ~${forecast.effectiveKbps} kbps`))}</span>
      </div>
      <div class="forecast-track" aria-hidden="true">
        <div class="forecast-fill" style="width:${barPct}%"></div>
      </div>
      ${
        forecast.willLikelyBloat
          ? `<div class="forecast-warn-row">
              <span>${esc(t(L, 'Video gốc đã nén khá chặt — cấu hình này có thể không giảm hoặc làm nặng hơn file gốc.', 'Source is already tightly compressed — this preset may barely shrink or enlarge the file.'))}</span>
              <button id="applyLighterSuggestionBtn" type="button" class="btn small" ${state.busy ? 'disabled' : ''}>${ICONS.refresh}<span>${esc(t(L, 'Dùng mức nhẹ hơn', 'Use Lighter Preset'))}</span></button>
            </div>`
          : ''
      }
    </div>
  `;
}

function renderVideoWorkspaceHtml(L: Lang, v: VideoAnalysisReport): string {
  const hwList = v.ffmpeg.hwAccel?.encoders ?? [];
  const forecast = estimateVideoOutput(v);
  const longEdge = Math.max(v.info.width, v.info.height);
  const resTone: TileTone = longEdge > 4096 ? 'err' : longEdge > 1920 ? 'warn' : 'ok';
  const resBadge =
    longEdge > 4096
      ? t(L, 'Vượt 4K', 'Over 4K')
      : longEdge > 1920
        ? t(L, 'Nên hạ', 'Downscale')
        : t(L, 'Chuẩn Web', 'Web OK');
  const fpsTone: TileTone = v.info.fps > 31 ? 'warn' : 'ok';
  const brTone: TileTone = v.avgMbps > 10 ? 'warn' : v.fileBytes > 25 * 1024 * 1024 ? 'warn' : 'ok';
  const codecTone: TileTone =
    v.info.isHdrOr10bit || (v.info.videoCodec && !/^(h264|vp8|vp9)$/i.test(v.info.videoCodec))
      ? 'warn'
      : 'ok';

  const presetCards: Array<{
    id: VideoPresetId;
    tone: TileTone;
    icon: string;
    title: string;
    desc: string;
    tag: string;
  }> = [
    {
      id: 'web25',
      tone: 'ok',
      icon: ICONS.target,
      title: t(L, 'Vừa chuẩn Web', 'Fit Web Limit'),
      desc: t(L, 'Tự tính độ phân giải & bitrate theo dung lượng đích', 'Auto-fits resolution & bitrate to target MB'),
      tag: `< ${state.videoTargetSizeMb ?? 24} MB`,
    },
    {
      id: 'led1080',
      tone: 'info',
      icon: ICONS.monitor,
      title: t(L, 'Sắc nét LED', 'Crisp LED'),
      desc: t(L, 'Màn LED lớn, giữ tối đa độ nét', 'Large LED walls, high clarity'),
      tag: '1080p · CRF 24',
    },
    {
      id: 'web720',
      tone: 'indigo',
      icon: ICONS.sparkles,
      title: t(L, 'Cân bằng Web', 'Balanced Web'),
      desc: t(L, 'Nạp mượt trình duyệt, nét vừa đủ', 'Smooth browser load & good detail'),
      tag: '720p · CRF 24',
    },
    {
      id: 'long480',
      tone: 'warn',
      icon: ICONS.film,
      title: t(L, 'Gọn video dài', 'Long Clip'),
      desc: t(L, 'Giảm sâu dung lượng cho clip 5–30 phút', 'Big savings on 5–30 min videos'),
      tag: '480p · CRF 28',
    },
    {
      id: 'tiny360',
      tone: 'slate',
      icon: ICONS.hardDrive,
      title: t(L, 'Siêu nhỏ', 'Ultra Small'),
      desc: t(L, 'Ép nhỏ tối đa để gửi nhanh / xem trước', 'Smallest footprint for fast sharing'),
      tag: '360p · CRF 32',
    },
  ];

  return `
    <section class="stats-bar tabular">
      ${renderStatTileHtml({
        icon: ICONS.monitor,
        tone: resTone,
        label: t(L, 'Độ phân giải', 'Resolution'),
        value: `${v.info.width} × ${v.info.height}`,
        badge: resBadge,
      })}
      ${renderStatTileHtml({
        icon: ICONS.clock,
        tone: 'info',
        label: t(L, 'Thời lượng', 'Duration'),
        value: formatDuration(v.info.durationSecs),
      })}
      ${renderStatTileHtml({
        icon: ICONS.gauge,
        tone: fpsTone,
        label: t(L, 'Khung hình (FPS)', 'Frame Rate'),
        value: v.info.fps > 0 ? `${v.info.fps.toFixed(1)} fps` : '—',
        badge: v.info.fps > 31 ? t(L, '>30 fps', '>30 fps') : t(L, 'Mượt', 'OK'),
      })}
      ${renderStatTileHtml({
        icon: ICONS.activity,
        tone: brTone,
        label: t(L, 'Dung lượng · Bitrate', 'Size · Bitrate'),
        value: `${formatBytes(v.fileBytes)} · ${v.avgMbps > 0 ? `${v.avgMbps.toFixed(1)} Mbps` : '—'}`,
        badge: v.webHardBlock
          ? t(L, 'Vượt trần', 'Blocked')
          : v.fileBytes > 25 * 1024 * 1024
            ? t(L, '>25 MB', '>25 MB')
            : t(L, 'Nhẹ', 'Light'),
      })}
      ${renderStatTileHtml({
        icon: ICONS.code,
        tone: codecTone,
        label: t(L, 'Codec / Âm thanh', 'Codec / Audio'),
        value: `${(v.info.videoCodec ?? '—').toUpperCase()} · ${v.info.hasAudio ? (v.info.audioCodec ?? 'audio').toUpperCase() : t(L, 'Không tiếng', 'Muted')}`,
        badge: codecTone === 'warn' ? t(L, 'Cần đổi', 'Convert') : t(L, 'Tương thích', 'WebGL2'),
      })}
    </section>

    <section class="diag-card ${v.webHardBlock ? 'tone-err' : v.heavy ? 'tone-warn' : 'tone-ok'}">
      <div class="diag-head">
        <span class="tile-icon ${v.webHardBlock ? 'tone-err' : v.heavy ? 'tone-warn' : 'tone-ok'}">${v.webHardBlock ? ICONS.errCircle : v.heavy ? ICONS.warnTriangle : ICONS.checkCircle}</span>
        <div>
          <strong>${esc(
            v.webHardBlock
              ? t(L, 'Video vượt giới hạn chặn cứng trên ALPHA LED Studio Web', 'Video exceeds ALPHA LED Studio Web hard limit')
              : v.heavy
                ? t(L, 'Chẩn đoán nhanh: Nên tối ưu trước khi nạp Web', 'Quick Diagnosis: Optimize recommended for Web')
                : t(L, 'Video đã gọn và sẵn sàng chạy mượt trên WebGL2', 'Video is compact and ready for smooth WebGL2 playback')
          )}</strong>
          ${
            v.reasons.length > 0
              ? `<ul class="diag-list">${v.reasons.map((r) => `<li>${esc(r)}</li>`).join('')}</ul>`
              : ''
          }
        </div>
      </div>
    </section>

    <section class="panel" style="margin-top:12px;">
      <div class="panel-head">
        <div class="panel-title">
          ${ICONS.sparkles}
          <h2>${esc(t(L, 'Chọn mục tiêu nén Video (1 chạm)', 'Choose Video Compression Goal'))}</h2>
          <span class="count-badge tabular">${esc(`FFmpeg · ${v.ffmpeg.source}${v.ffmpeg.version ? ` ${v.ffmpeg.version}` : ''}`)}</span>
        </div>
      </div>

      <div class="preset-card-grid" role="group" aria-label="${esc(t(L, 'Chế độ nén video', 'Video compression preset'))}">
        ${presetCards
          .map((c) => {
            const active = state.videoPreset === c.id;
            return `<button type="button" aria-pressed="${active ? 'true' : 'false'}" class="preset-card tone-${c.tone} ${active ? 'is-active' : ''}" data-video-preset="${c.id}" ${state.busy ? 'disabled' : ''}>
              <div class="preset-card-top">
                <span class="tile-icon tone-${c.tone}">${c.icon}</span>
                <span class="preset-card-tag tabular">${esc(c.tag)}</span>
              </div>
              <div class="preset-card-title">${esc(c.title)}</div>
              <div class="preset-card-desc">${esc(c.desc)}</div>
            </button>`;
          })
          .join('')}
      </div>

      ${
        state.videoPreset === 'web25'
          ? `<div class="target-mb-bar">
              <div class="target-mb-label">${ICONS.target}<span>${esc(t(L, 'Dung lượng mục tiêu (MB):', 'Target File Size (MB):'))}</span></div>
              <div class="target-mb-controls">
                ${[15, 24, 50, 100]
                  .map(
                    (mb) =>
                      `<button type="button" class="btn small tabular ${state.videoTargetSizeMb === mb ? 'active' : ''}" data-target-mb="${mb}" ${state.busy ? 'disabled' : ''}>${mb} MB${mb === 24 ? ` · ${esc(t(L, 'Web', 'Web'))}` : ''}</button>`
                  )
                  .join('')}
                <label class="target-mb-custom">
                  <span class="sr-only">${esc(t(L, 'Nhập dung lượng MB tùy chỉnh', 'Custom target MB'))}</span>
                  <input id="targetMbInput" type="number" min="2" max="1000" step="1" class="field-select target-mb-input tabular" value="${state.videoTargetSizeMb ?? 24}" ${state.busy ? 'disabled' : ''} />
                  <span>MB</span>
                </label>
              </div>
              <div class="target-mb-hint tabular">${esc(t(L, `Tự động chọn: <= ${forecast.effectiveHeight}p · ~${forecast.effectiveKbps} kbps video`, `Auto plan: <= ${forecast.effectiveHeight}p · ~${forecast.effectiveKbps} kbps video`))}</div>
            </div>`
          : ''
      }

      <div id="videoForecastContainer">
        ${renderVideoForecastBoxHtml(L, v, forecast)}
      </div>

      <details id="videoAdvDetails" class="adv-disclosure" ${state.videoAdvOpen ? 'open' : ''}>
        <summary class="adv-summary">
          <span>${esc(t(L, 'Tùy chỉnh nâng cao (Độ phân giải, FPS, CRF, Codec, GPU)', 'Advanced Settings (Resolution, FPS, CRF, Codec, GPU)'))}</span>
          <span class="adv-pill tabular">${esc(
            `${state.videoMaxHeight === 0 ? t(L, 'Gốc', 'Orig') : `${state.videoMaxHeight}p`} · CRF ${state.videoCrf} · ${state.videoCodec.toUpperCase()}${state.videoStripAudio ? ' · Mute' : ''}`
          )}</span>
        </summary>
        <div class="adv-body">
          <div class="adv-grid-2">
            <div class="field-group">
              <label for="vidResSelect">${esc(t(L, 'Giới hạn độ phân giải (không phóng to)', 'Max resolution cap (never upscales)'))}</label>
              <select id="vidResSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
                <option value="1080" ${state.videoMaxHeight === 1080 ? 'selected' : ''}>${esc(t(L, 'Full HD 1080p (<= 1920×1080)', 'Full HD 1080p (<= 1920×1080)'))}</option>
                <option value="720" ${state.videoMaxHeight === 720 ? 'selected' : ''}>${esc(t(L, 'HD 720p (<= 1280×720)', 'HD 720p (<= 1280×720)'))}</option>
                <option value="540" ${state.videoMaxHeight === 540 ? 'selected' : ''}>${esc(t(L, 'qHD 540p (<= 960×540)', 'qHD 540p (<= 960×540)'))}</option>
                <option value="480" ${state.videoMaxHeight === 480 ? 'selected' : ''}>${esc(t(L, 'SD 480p (<= 854×480)', 'SD 480p (<= 854×480)'))}</option>
                <option value="360" ${state.videoMaxHeight === 360 ? 'selected' : ''}>${esc(t(L, '360p (<= 640×360)', '360p (<= 640×360)'))}</option>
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
              <select id="vidCrfSelect" class="field-select" ${state.busy || state.videoTargetSizeMb !== null ? 'disabled' : ''}>
                <option value="22" ${state.videoCrf === 22 ? 'selected' : ''}>${esc(t(L, 'Cao (CRF 22) · Sắc nét', 'High (CRF 22) · Crisp detail'))}</option>
                <option value="24" ${state.videoCrf === 24 ? 'selected' : ''}>${esc(t(L, 'Cân bằng (CRF 24) · Khuyến nghị', 'Balanced (CRF 24) · Recommended'))}</option>
                <option value="28" ${state.videoCrf === 28 ? 'selected' : ''}>${esc(t(L, 'Nhẹ (CRF 28) · File nhỏ', 'Compact (CRF 28) · Small file'))}</option>
                <option value="32" ${state.videoCrf === 32 ? 'selected' : ''}>${esc(t(L, 'Siêu nhẹ (CRF 32) · Ép dung lượng', 'Ultra compact (CRF 32) · Max squeeze'))}</option>
              </select>
            </div>

            <div class="field-group">
              <label for="vidCodecSelect">${esc(t(L, 'Định dạng & Codec đầu ra', 'Output Container & Codec'))}</label>
              <select id="vidCodecSelect" class="field-select" ${state.busy ? 'disabled' : ''}>
                <option value="h264" ${state.videoCodec === 'h264' ? 'selected' : ''}>${esc(t(L, 'MP4 H.264 (Mọi trình duyệt WebGL2)', 'MP4 H.264 (Universal WebGL2)'))}</option>
                <option value="vp9" ${state.videoCodec === 'vp9' ? 'selected' : ''} ${v.ffmpeg.hasVp9 ? '' : 'disabled'}>${esc(t(L, 'WebM VP9 + Opus (Nhỏ hơn, chậm hơn)', 'WebM VP9 + Opus (Smaller, slower)'))}</option>
              </select>
            </div>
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
                      <span>${esc(t(L, `Tăng tốc GPU (${hwList.join(', ')}) — nhanh hơn`, `GPU Acceleration (${hwList.join(', ')}) — faster`))}</span>
                    </div>
                    <div class="toggle-card-desc">${esc(t(L, 'Bật để nén siêu tốc; tắt nếu muốn CPU libx264 nén file nhỏ nhất có thể.', 'Enable for fastest speed; disable to let CPU libx264 produce the smallest possible file.'))}</div>
                  </div>
                </label>`
              : ''
          }
        </div>
      </details>

      <div class="actions-row">
        <button id="optimizeVideoBtn" type="button" class="btn primary" ${state.busy || state.updating ? 'disabled' : ''}>${ICONS.exportGlb}<span>${esc(t(L, 'Tối ưu & Xuất Video...', 'Optimize & Export Video...'))}</span></button>
      </div>
    </section>
  `;
}

function renderBatchQueueHtml(L: Lang): string {
  const items = state.batchQueue;
  const doneItems = items.filter((i) => i.status === 'done');
  const pendingItems = items.filter((i) => i.status === 'queued' || i.status === 'error' || i.status === 'cancelled');
  const pendingCount = pendingItems.length;
  const hasPending3d = pendingItems.some((i) => i.kind === 'mesh' || i.kind === 'ledstudio');
  const totalBefore = doneItems.reduce((acc, i) => acc + (i.inputBytes ?? 0), 0);
  const totalAfter = doneItems.reduce((acc, i) => acc + (i.outputBytes ?? 0), 0);
  const totalSavedPct = totalBefore > 0 ? Math.round((1 - totalAfter / totalBefore) * 1000) / 10 : 0;

  return `
    <section class="panel batch-panel">
      <div class="panel-head">
        <div class="panel-title">
          ${ICONS.list}
          <h2>${esc(t(L, 'Cấu hình chung & Hàng đợi xử lý', 'Batch Settings & Queue'))}</h2>
          <span class="count-badge tabular">${esc(t(L, `${doneItems.length}/${items.length} hoàn tất`, `${doneItems.length}/${items.length} done`))}</span>
        </div>
        <div class="panel-tools">
          <button id="batchOutDirBtn" type="button" class="btn small" ${state.batchRunning ? 'disabled' : ''} title="${esc(state.batchOutDir ?? t(L, 'Xuất cùng thư mục với từng file gốc', 'Save next to each original file'))}">${ICONS.folderOpen}<span>${esc(
            state.batchOutDir
              ? state.batchOutDir.split(/[/\\]/).filter(Boolean).pop() || state.batchOutDir
              : t(L, 'Cùng thư mục gốc', 'Same as source folder')
          )}</span></button>
          ${
            state.batchOutDir
              ? `<button id="batchResetOutDirBtn" type="button" class="btn small" ${state.batchRunning ? 'disabled' : ''}>${esc(t(L, 'Mặc định', 'Reset'))}</button>`
              : ''
          }
          <button id="clearBatchBtn" type="button" class="btn small" ${state.batchRunning ? 'disabled' : ''}>${ICONS.trash}<span>${esc(t(L, 'Xóa hết', 'Clear'))}</span></button>
        </div>
      </div>

      <div class="batch-presets-bar">
        <div class="batch-preset-group">
          <span class="batch-preset-lbl">${ICONS.film}<span>${esc(t(L, 'Video:', 'Video:'))}</span></span>
          ${(
            [
              ['web25', '< 25 MB'],
              ['led1080', '1080p'],
              ['web720', '720p'],
              ['long480', '480p'],
              ['tiny360', '360p'],
            ] as Array<[VideoPresetId, string]>
          )
            .map(
              ([id, lbl]) =>
                `<button type="button" class="btn small tabular ${state.videoPreset === id ? 'active' : ''}" data-video-preset="${id}" ${state.batchRunning ? 'disabled' : ''}>${esc(lbl)}</button>`
            )
            .join('')}
        </div>
        <div class="batch-preset-group">
          <span class="batch-preset-lbl">${ICONS.cube}<span>${esc(t(L, '3D:', '3D:'))}</span></span>
          ${(
            [
              ['web1pass', t(L, 'Chuẩn Web', 'Web 1-Pass')],
              ['highDetail', t(L, 'Chi tiết cao', 'High Detail')],
              ['ultraLight', t(L, 'Siêu nhẹ', 'Ultra Light')],
            ] as Array<[StagePresetId, string]>
          )
            .map(
              ([id, lbl]) =>
                `<button type="button" class="btn small ${state.stagePreset === id ? 'active' : ''}" data-stage-preset="${id}" ${state.batchRunning ? 'disabled' : ''}>${esc(lbl)}</button>`
            )
            .join('')}
        </div>
      </div>

      ${
        doneItems.length > 0
          ? `<div class="batch-summary-strip tabular">
              ${ICONS.checkCircle}
              <span>${esc(t(L, `Đã xong ${doneItems.length}/${items.length} tệp:`, `Completed ${doneItems.length}/${items.length} file(s):`))}</span>
              <strong>${esc(`${formatBytes(totalBefore)} → ${formatBytes(totalAfter)}`)}</strong>
              <span class="delta-badge">${totalSavedPct >= 0 ? `-${totalSavedPct}%` : `+${Math.abs(totalSavedPct)}%`}</span>
            </div>`
          : ''
      }

      <ul class="batch-list">
        ${items
          .map((item) => {
            const icon = item.kind === 'video' ? ICONS.film : item.kind === 'ledstudio' ? ICONS.shield : ICONS.cube;
            const tone: TileTone = item.kind === 'video' ? 'indigo' : item.kind === 'ledstudio' ? 'warn' : 'info';
            const statusTone: TileTone =
              item.status === 'done'
                ? item.qualityStatus === 'degraded'
                  ? 'err'
                  : 'ok'
                : item.status === 'error'
                  ? 'err'
                  : item.status === 'running'
                    ? 'info'
                    : 'slate';
            const pmDeg = item.qualityPostMergeDegradedCount ?? 0;
            const pmSuffix = pmDeg > 0 ? t(L, ` + ${pmDeg} gộp`, ` + ${pmDeg} merged`) : '';
            const qualitySuffix =
              item.status === 'done' && item.qualityStatus === 'degraded'
                ? ` · ${t(
                    L,
                    `Mất chi tiết (${item.qualityDegradedCount ?? 0}/${item.qualityMeasuredCount ?? item.qualityDegradedCount ?? 0}${pmSuffix})`,
                    `Degraded (${item.qualityDegradedCount ?? 0}/${item.qualityMeasuredCount ?? item.qualityDegradedCount ?? 0}${pmSuffix})`
                  )}`
                : item.status === 'done' && item.qualityStatus === 'ok'
                  ? ` · ${t(
                      L,
                      `Hình đạt (p95 ${(item.qualityMaxP95Mm ?? 0).toFixed(1)} mm)`,
                      `Shape OK (p95 ${(item.qualityMaxP95Mm ?? 0).toFixed(1)} mm)`
                    )}`
                  : '';
            const statusText =
              item.status === 'done'
                ? `${formatBytes(item.inputBytes ?? 0)} → ${formatBytes(item.outputBytes ?? 0)} (${(item.savingsPct ?? 0) >= 0 ? `-${item.savingsPct}%` : `+${Math.abs(item.savingsPct ?? 0)}%`})${qualitySuffix}`
                : item.status === 'running'
                  ? `${item.progressPct}% · ${item.progressMsg}`
                  : item.status === 'error'
                    ? item.error || t(L, 'Lỗi xử lý', 'Error')
                    : item.status === 'cancelled'
                      ? t(L, 'Đã hủy', 'Cancelled')
                      : t(L, 'Chờ xử lý', 'Queued');
            return `<li class="batch-row is-${item.status}">
              <span class="tile-icon tone-${tone}">${icon}</span>
              <div class="batch-row-info">
                <div class="batch-row-head">
                  <strong title="${esc(item.path)}">${esc(item.fileName)}</strong>
                  ${item.detail ? `<span class="batch-detail tabular">${esc(item.detail)}</span>` : ''}
                </div>
                <div id="batchLbl-${item.id}" class="batch-row-status tone-${statusTone} tabular">${esc(statusText)}</div>
                ${
                  item.status === 'running'
                    ? `<div class="batch-mini-track"><div id="batchFill-${item.id}" class="batch-mini-fill" style="width:${item.progressPct}%"></div></div>`
                    : ''
                }
              </div>
              <div class="batch-row-actions">
                ${
                  item.outputPath
                    ? `<button type="button" class="btn small" data-reveal-path="${esc(item.outputPath)}" aria-label="${esc(t(L, 'Mở thư mục chứa file', 'Reveal in folder'))}" title="${esc(t(L, 'Mở thư mục chứa file', 'Reveal in folder'))}">${ICONS.folderOpen}</button>
                       <button type="button" class="btn small" data-open-path="${esc(item.outputPath)}" aria-label="${esc(t(L, 'Mở xem file', 'Open file'))}" title="${esc(t(L, 'Mở xem file', 'Open file'))}">${ICONS.play}</button>`
                    : `<button type="button" class="btn small" data-inspect-batch="${esc(item.path)}" ${state.batchRunning ? 'disabled' : ''} aria-label="${esc(t(L, 'Mở xem chi tiết 1 file này', 'Inspect this file individually'))}" title="${esc(t(L, 'Mở xem chi tiết 1 file này', 'Inspect this file individually'))}">${ICONS.sliders}</button>`
                }
                <button type="button" class="btn small" data-remove-batch="${item.id}" ${state.batchRunning ? 'disabled' : ''} aria-label="${esc(t(L, 'Xóa khỏi hàng đợi', 'Remove from queue'))}" title="${esc(t(L, 'Xóa khỏi hàng đợi', 'Remove from queue'))}">${ICONS.trash}</button>
              </div>
            </li>`;
          })
          .join('')}
      </ul>

      <div class="actions-row">
        ${
          state.batchRunning
            ? `<button id="stopBatchBtn" type="button" class="btn danger">${esc(t(L, 'Dừng hàng đợi', 'Stop Queue'))}</button>`
            : `<button id="runBatchBtn" type="button" class="btn primary" ${pendingCount === 0 || state.busy || (!state.webProfile && hasPending3d) ? 'disabled' : ''} ${!state.webProfile && hasPending3d ? `title="${esc(t(L, 'Chưa nạp được cấu hình mặc định từ lõi Rust (get_web_profile)', 'Core Web profile failed to load (get_web_profile)'))}"` : ''}>${ICONS.exportGlb}<span>${esc(t(L, `Bắt đầu nén ${pendingCount} tệp`, `Start Optimizing ${pendingCount} File(s)`))}</span></button>`
        }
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
      <div class="topbar-head">
        <div class="topbar-brand">
          <div class="brand-mark"><img src="./mesh-optimizer-logo.webp" alt="ALPHA Mesh Optimizer" width="38" height="38" /></div>
          <div class="brand-copy">
            <div class="brand-title-row">
              <h1>ALPHA Mesh Optimizer</h1>
              <span class="version-badge tabular">v${esc(state.caps?.version ?? '1.7.0')}</span>
            </div>
            <p class="brand-subtitle">${esc(t(L, 'Tối ưu sân khấu 3D cỡ lớn (80 MB – 2+ GB) & Video LED · Xuất GLB Meshopt / .LEDSTUDIO / MP4 WebGL2', 'Optimize large 3D stages (80 MB – 2+ GB) & LED Videos · Export Meshopt GLB / .LEDSTUDIO / WebGL2 MP4'))}</p>
          </div>
        </div>
        <div class="topbar-prefs">
          ${
            state.update
              ? `<button id="updateBtn" type="button" class="btn primary small" title="${esc(state.update.notes)}" ${state.busy || state.batchRunning || state.updating ? 'disabled' : ''}>${ICONS.download}<span>${esc(
                  state.update.canSelfUpdate === false
                    ? t(L, `Tải bản v${state.update.latest}`, `Download v${state.update.latest}`)
                    : state.updating
                      ? t(L, 'Đang tải bản cập nhật...', 'Downloading update...')
                      : t(L, `Cập nhật v${state.update.latest}`, `Update to v${state.update.latest}`)
                )}</span></button>`
              : ''
          }
          ${renderThemeSwitcherHtml(L)}
          <button id="langToggle" type="button" class="btn small lang-btn" title="${esc(t(L, 'Chuyển sang tiếng Anh', 'Switch to Vietnamese'))}">${
            L === 'vi'
              ? `${ICONS.flagEn}<span>EN</span>`
              : `${ICONS.flagVn}<span>VI</span>`
          }</button>
          <button id="tourHelpBtn" type="button" class="btn small icon-btn" aria-label="${esc(t(L, 'Xem hướng dẫn nhanh (Tour)', 'Quick Guided Tour'))}" title="${esc(t(L, 'Xem hướng dẫn nhanh (Tour)', 'Quick Guided Tour'))}">${ICONS.helpCircle}</button>
        </div>
      </div>
      <div class="topbar-bar">
        <div class="topbar-status-group">
          <button
            id="webBridgeBtn"
            type="button"
            class="btn small bridge-pill tabular${state.bridge?.running ? ' is-on' : ''}"
            ${state.bridgeBusy ? 'disabled' : ''}
            title="${esc(
              state.bridge?.running
                ? t(
                    L,
                    `Local Web Bridge đang bật trên 127.0.0.1:${state.bridge.port}. Đóng cửa sổ sẽ thu gọn xuống khay hệ thống để giữ kết nối Web. Bấm để tắt.`,
                    `Local Web Bridge is active on 127.0.0.1:${state.bridge.port}. Closing the window minimizes to System Tray to keep Web Bridge alive. Click to stop.`
                  )
                : t(
                    L,
                    'Bật Local Web Bridge (127.0.0.1:47821) để ALPHA LED Studio Web tự động giảm mesh & nén video.',
                    'Enable Local Web Bridge (127.0.0.1:47821) so ALPHA LED Studio Web can auto-optimize meshes & videos.'
                  )
            )}"
          >${ICONS.plugSm}<span>${esc(
            state.bridge?.running
              ? t(L, `Web Bridge :${state.bridge.port}`, `Web Bridge :${state.bridge.port}`)
              : t(L, 'Web Bridge: Tắt', 'Web Bridge: Off')
          )}</span><span class="bridge-dot" aria-hidden="true"></span></button>
          ${
            state.autostart?.supported
              ? `<button
                  id="autostartBtn"
                  type="button"
                  class="btn small bridge-pill${state.autostart.enabled ? ' is-on' : ''}"
                  ${state.autostartBusy ? 'disabled' : ''}
                  title="${esc(
                    t(
                      L,
                      'Tự khởi động ngầm Local Bridge ở khay hệ thống khi mở Windows để ALPHA LED Studio Web kết nối tức thì.',
                      'Auto-start Local Bridge quietly in the System Tray with Windows for instant ALPHA LED Studio Web connection.'
                    )
                  )}"
                >${ICONS.power}<span>${esc(
                  state.autostart.enabled
                    ? t(L, 'Chạy nền: Bật', 'Auto-run: On')
                    : t(L, 'Chạy nền: Tắt', 'Auto-run: Off')
                )}</span></button>`
              : ''
          }
          <span class="status-pill tabular"><span class="status-dot" aria-hidden="true"></span>${esc(t(L, `Offline · ${state.caps?.cpuThreads ?? '-'} luồng`, `Offline · ${state.caps?.cpuThreads ?? '-'} threads`))}</span>
        </div>
        <div class="topbar-launch-group">
          <button
            id="openWebStudioBtn"
            type="button"
            class="btn small btn-external-web"
            title="${esc(
              t(
                L,
                'Mở Alpha LED Studio Web trên trình duyệt ngoài và tự động kết nối Local Bridge',
                'Open Alpha LED Studio Web in your external browser and connect Local Bridge automatically'
              )
            )}"
          >${ICONS.globe}<span>${esc(t(L, 'Mở LED Studio Web', 'Open LED Studio Web'))}</span>${ICONS.externalArrow}</button>
        </div>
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
              <div class="result-actions">
                <button type="button" class="btn small" data-reveal-path="${esc(state.videoResult.outputPath)}">${ICONS.folderOpen}<span>${esc(t(L, 'Mở thư mục', 'Reveal in Folder'))}</span></button>
                <button type="button" class="btn small" data-open-path="${esc(state.videoResult.outputPath)}">${ICONS.play}<span>${esc(t(L, 'Mở xem video', 'Play Video'))}</span></button>
                <button type="button" class="btn small" data-copy-path="${esc(state.videoResult.outputPath)}">${ICONS.copy}<span>${esc(state.copiedPath === state.videoResult.outputPath ? t(L, 'Đã chép!', 'Copied!') : t(L, 'Chép đường dẫn', 'Copy Path'))}</span></button>
                <button id="recompressLighterBtn" type="button" class="btn small" ${state.busy ? 'disabled' : ''}>${ICONS.refresh}<span>${esc(t(L, 'Nén nhẹ hơn nữa', 'Compress Lighter'))}</span></button>
              </div>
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
        ? (() => {
            const res = state.result;
            const q = res.quality;
            const isDegraded = q?.status === 'degraded';
            const degradedTotal = q ? Math.max(q.measuredMeshCount ?? q.degradedMeshCount, q.degradedMeshCount) : 0;
            const postMergeDeg = q?.postMergeDegradedCount ?? 0;
            const uncheckedComps = q?.uncheckedComponents ?? 0;
            const totalDegCount = q ? q.degradedMeshCount + postMergeDeg : 0;
            const degradedItems = q ? q.worstMeshes.filter((m) => m.degraded) : [];
            const degradedPruned = q ? q.prunedMeshes.filter((p) => p.degraded) : [];
            const hasRepeated = Boolean(
              a && (a.totalTris > a.uniqueTris || a.meshCount > a.uniqueMeshCount)
            );
            const showInstAdvice = isDegraded && !res.preservedInstances && hasRepeated;
            const droppableMap = new Map<number, { index: number; name: string; label: string; origTris: number }>();
            for (const m of degradedItems) {
              if (!m.postMerge && !droppableMap.has(m.index)) {
                const edgeLimitMm = m.thresholdMm * QUALITY_EDGE_P95_FACTOR;
                const edgeP95 = m.edgeP95Mm ?? 0;
                const isEdgeOnly =
                  Number.isFinite(m.p95Mm) && m.p95Mm <= m.thresholdMm && edgeP95 > edgeLimitMm;
                const isLostOnly =
                  m.lostComponents > 0 &&
                  Number.isFinite(m.p95Mm) &&
                  m.p95Mm <= m.thresholdMm &&
                  edgeP95 <= edgeLimitMm;
                droppableMap.set(m.index, {
                  index: m.index,
                  name: m.name,
                  label: !Number.isFinite(m.p95Mm)
                    ? t(L, 'bị rỗng', 'empty')
                    : isEdgeOnly
                      ? `${t(L, 'viền', 'edge')} p95 ${edgeP95.toFixed(1)} / ${edgeLimitMm.toFixed(1)} mm`
                      : isLostOnly
                        ? t(L, `mất ${m.lostComponents} phần rời`, `${m.lostComponents} part(s) lost`)
                        : `p95 ${m.p95Mm.toFixed(1)} / ${m.thresholdMm.toFixed(1)} mm`,
                  origTris: m.origTris,
                });
              }
            }
            for (const p of degradedPruned) {
              if (!droppableMap.has(p.index)) {
                droppableMap.set(p.index, {
                  index: p.index,
                  name: p.name,
                  label: t(
                    L,
                    `bị loại (${((p.worldExtentM ?? 0) * 1000).toFixed(1)} mm)`,
                    `pruned (${((p.worldExtentM ?? 0) * 1000).toFixed(1)} mm)`
                  ),
                  origTris: p.origTris,
                });
              }
            }
            const droppableMeshes = Array.from(droppableMap.values());
            const calloutTone = isDegraded ? 'err' : !res.webReady || res.postHeavy ? 'warn' : 'ok';
            const calloutIcon = isDegraded ? ICONS.errCircle : !res.webReady || res.postHeavy ? ICONS.warnTriangle : ICONS.checkCircle;
            const calloutTitle = isDegraded
              ? q!.degradedMeshCount > 0
                ? t(
                    L,
                    `Đã xuất file nhưng ${q!.degradedMeshCount}/${degradedTotal} vật gốc bị mất chi tiết hình học${postMergeDeg > 0 ? ` (+ ${postMergeDeg} mảng sau gộp)` : ''}`,
                    `Exported, but ${q!.degradedMeshCount} of ${degradedTotal} original mesh(es) lost geometric detail${postMergeDeg > 0 ? ` (+ ${postMergeDeg} post-merge chunk(s))` : ''}`
                  )
                : t(
                    L,
                    `Đã xuất file nhưng ${postMergeDeg} mảng sau gộp bị mất chi tiết hình học`,
                    `Exported, but ${postMergeDeg} post-merge chunk(s) lost geometric detail`
                  )
              : res.outputKind === 'ledstudio'
                ? t(L, 'Xuất .LEDSTUDIO tối ưu thành công!', 'Optimized .LEDSTUDIO exported successfully!')
                : res.webReady
                  ? t(L, 'Xuất GLB tối ưu thành công!', 'Optimized GLB exported successfully!')
                  : t(L, 'Đã xuất GLB nhưng vẫn vượt chuẩn mượt Web', 'GLB exported, but still above smooth Web limits');
            const summaryLines: string[] = [];
            for (const m of degradedItems.slice(0, 6)) {
              const edgeLimitMm = m.thresholdMm * QUALITY_EDGE_P95_FACTOR;
              const edgeP95 = m.edgeP95Mm ?? 0;
              const isEdgeOnly =
                Number.isFinite(m.p95Mm) && m.p95Mm <= m.thresholdMm && edgeP95 > edgeLimitMm;
              const isLostOnly =
                m.lostComponents > 0 &&
                Number.isFinite(m.p95Mm) &&
                m.p95Mm <= m.thresholdMm &&
                edgeP95 <= edgeLimitMm;
              const devText = !Number.isFinite(m.p95Mm)
                ? t(L, 'mất toàn bộ lưới', 'empty mesh')
                : isEdgeOnly
                  ? `${t(L, 'viền', 'edge')} p95 ${edgeP95.toFixed(1)} mm > ${edgeLimitMm.toFixed(1)} mm`
                  : isLostOnly
                    ? t(L, `mất ${m.lostComponents} phần rời`, `${m.lostComponents} detached part(s) lost`)
                    : `p95 ${m.p95Mm.toFixed(1)} mm > ${m.thresholdMm.toFixed(1)} mm`;
              const lostText =
                !isLostOnly && m.lostComponents > 0
                  ? t(L, ` · mất ${m.lostComponents} phần rời`, ` · ${m.lostComponents} detached part(s) lost`)
                  : '';
              summaryLines.push(`${m.name} (#${m.index}): ${devText}${lostText}`);
            }
            if (summaryLines.length < 6) {
              for (const p of degradedPruned.slice(0, 6 - summaryLines.length)) {
                summaryLines.push(
                  `${p.name} (#${p.index}): ${t(
                    L,
                    `bị loại bỏ (${((p.worldExtentM ?? 0) * 1000).toFixed(1)} mm, ${p.instanceCount ?? 0} bản sao)`,
                    `pruned (${((p.worldExtentM ?? 0) * 1000).toFixed(1)} mm, ${p.instanceCount ?? 0} instances)`
                  )}`
                );
              }
            }
            const moreCount = q ? Math.max(0, totalDegCount - summaryLines.length) : 0;
            return `<div class="callout ${calloutTone}">
            ${calloutIcon}
            <div class="callout-body">
              <strong>
                ${esc(calloutTitle)}
                ${
                  res.webReady && !isDegraded
                    ? `<span class="web-ready-pill">${esc(t(L, 'Đạt chuẩn Web · Nhập 1 lần thành công', 'Web-ready · 1-pass clean import'))}</span>`
                    : ''
                }
              </strong>
              <div class="result-metrics tabular">
                <span>${esc(formatBytes(res.inputBytes))} → <b>${esc(formatBytes(res.outputBytes))}</b></span>
                <span class="delta-badge">${res.byteSavingsPct >= 0 ? `-${res.byteSavingsPct}%` : `+${Math.abs(res.byteSavingsPct)}%`}</span>
                ${
                  res.preservedInstances
                    ? `<span>· <b>${(res.uniqueTris ?? res.afterTris).toLocaleString()}</b> ${esc(t(L, 'tam giác riêng biệt', 'unique tris'))} (${res.afterTris.toLocaleString()} ${esc(t(L, 'dựng hình', 'rendered'))})</span>
                       <span class="delta-badge">${res.triSavingsPct >= 0 ? `-${res.triSavingsPct}%` : `+${Math.abs(res.triSavingsPct)}%`}</span>
                       <span>· <b>${(res.drawCalls ?? res.meshCount).toLocaleString()}</b> ${esc(t(L, 'draw call', 'draw calls'))}</span>`
                    : `<span>· ${res.beforeTris.toLocaleString()} → <b>${res.afterTris.toLocaleString()}</b> tris</span>
                       <span class="delta-badge">${res.triSavingsPct >= 0 ? `-${res.triSavingsPct}%` : `+${Math.abs(res.triSavingsPct)}%`}</span>
                       <span>· ${res.beforeMeshCount.toLocaleString()} → <b>${res.meshCount.toLocaleString()}</b> mesh</span>`
                }
                ${
                  res.charactersOptimized > 0
                    ? `<span>· ${res.charactersOptimized} ${esc(t(L, 'nhân vật:', 'character(s):'))} ${esc(formatBytes(res.characterBytesBefore))} → <b>${esc(formatBytes(res.characterBytesAfter))}</b></span>`
                    : ''
                }
                ${
                  res.videosOptimized > 0
                    ? `<span>· ${res.videosOptimized} ${esc(t(L, 'video:', 'video(s):'))} ${esc(formatBytes(res.videoBytesBefore))} → <b>${esc(formatBytes(res.videoBytesAfter))}</b>${res.cropsRescaled > 0 ? ` (${res.cropsRescaled} crop)` : ''}</span>`
                    : ''
                }
                ${
                  res.passesRun > 1
                    ? `<span>· ${res.passesRun} ${esc(t(L, 'vòng hội tụ', 'fit passes'))}</span>`
                    : ''
                }
                ${
                  res.outputKind !== 'ledstudio'
                    ? `<span>· ${esc(res.usedMeshopt ? t(L, 'Meshopt Web', 'Meshopt Web') : t(L, 'glTF 2.0 chuẩn (Blender + Web)', 'Pure glTF 2.0 (Blender + Web)'))}</span>`
                    : ''
                }
                ${
                  res.preservedInstances && (res.instancedGroups ?? 0) > 0
                    ? `<span>· ${esc(t(L, `GPU Instancing: ${res.instancedGroups} nhóm (${(res.totalInstances ?? 0).toLocaleString()} bản sao)`, `GPU Instancing: ${res.instancedGroups} groups (${(res.totalInstances ?? 0).toLocaleString()} inst)`))}</span>`
                    : ''
                }
                ${
                  q && q.status === 'ok'
                    ? `<span>· ${esc(t(L, `Sai lệch lớn nhất: p95 ${q.maxP95Mm.toFixed(1)} mm (tối đa ${q.maxErrorMm.toFixed(1)} mm)`, `Max deviation: p95 ${q.maxP95Mm.toFixed(1)} mm (max ${q.maxErrorMm.toFixed(1)} mm)`))}</span>`
                    : ''
                }
                <span>· ${res.elapsedMs.toLocaleString()} ms</span>
              </div>
              <div class="result-path">${esc(t(L, 'Đầu ra:', 'Output:'))} <code>${esc(res.outputPath)}</code></div>
              <div class="result-actions">
                <button type="button" class="btn small" data-reveal-path="${esc(res.outputPath)}">${ICONS.folderOpen}<span>${esc(t(L, 'Mở thư mục', 'Reveal in Folder'))}</span></button>
                <button type="button" class="btn small" data-copy-path="${esc(res.outputPath)}">${ICONS.copy}<span>${esc(state.copiedPath === res.outputPath ? t(L, 'Đã chép!', 'Copied!') : t(L, 'Chép đường dẫn', 'Copy Path'))}</span></button>
              </div>
              ${
                isDegraded && q
                  ? `<div class="post-err-box">
                      <strong>${esc(
                        q.degradedMeshCount > 0
                          ? t(
                              L,
                              `Phát hiện mất chi tiết ở ${q.degradedMeshCount}/${degradedTotal} vật gốc${postMergeDeg > 0 ? ` (+ ${postMergeDeg} mảng sau gộp)` : ''} (không gắn nhãn đạt chuẩn Web):`,
                              `Geometric detail loss detected on ${q.degradedMeshCount} of ${degradedTotal} original mesh(es)${postMergeDeg > 0 ? ` (+ ${postMergeDeg} post-merge chunk(s))` : ''} (not marked Web-ready):`
                            )
                          : t(
                              L,
                              `Phát hiện mất chi tiết ở ${postMergeDeg} mảng sau gộp (không gắn nhãn đạt chuẩn Web):`,
                              `Geometric detail loss detected on ${postMergeDeg} post-merge chunk(s) (not marked Web-ready):`
                            )
                      )}</strong>
                      ${
                        uncheckedComps > 0
                          ? `<div class="quality-note">${esc(
                              t(
                                L,
                                `Lưu ý: ${uncheckedComps} phần rời vượt trần lấy mẫu nên chưa được kiểm tra chi tiết.`,
                                `Note: ${uncheckedComps} detached component(s) exceeded the sampling cap and were not checked.`
                              )
                            )}</div>`
                          : ''
                      }
                      ${
                        showInstAdvice
                          ? `<div class="quality-first-advice">${esc(
                              t(
                                L,
                                'Khuyến nghị ưu tiên: Bật "Giữ GPU instances" để giữ chi tiết vật thể chính mà vẫn đạt ngân sách Web.',
                                'Top recommendation: Enable "Preserve GPU instances" to keep hero geometry intact within the Web budget.'
                              )
                            )}</div>`
                          : ''
                      }
                      <ul class="quality-mesh-list tabular">
                        ${summaryLines.map((line) => `<li>${esc(line)}</li>`).join('')}
                        ${
                          moreCount > 0
                            ? `<li>${esc(t(L, `…và ${moreCount} vật khác vượt ngưỡng`, `…and ${moreCount} more degraded mesh(es)`))}</li>`
                            : ''
                        }
                      </ul>
                      <div class="quality-actions">
                        <button id="keepShapeRetryBtn" type="button" class="btn small primary" ${state.busy ? 'disabled' : ''}>${esc(t(L, 'Giữ hình (file nặng hơn)', 'Keep Shape (Larger File)'))}</button>
                        <button id="toggleDropPickerBtn" type="button" class="btn small" ${state.busy || res.isLedstudio || droppableMeshes.length === 0 ? 'disabled' : ''}>${esc(t(L, 'Bỏ bớt vật…', 'Drop Meshes…'))}</button>
                      </div>
                      ${
                        res.isLedstudio
                          ? `<div class="quality-note">${esc(t(L, 'Dự án .ledstudio không hỗ trợ bỏ bớt vật để tránh lệch chỉ số mesh của màn hình LED.', 'Dropping meshes is disabled for .ledstudio projects to preserve LED screen mesh indices.'))}</div>`
                          : ''
                      }
                      ${
                        state.dropPickerOpen && !res.isLedstudio
                          ? `<div class="drop-picker-panel">
                              <div class="drop-picker-head">${esc(t(L, 'Chọn các vật muốn bỏ hẳn rồi chạy lại:', 'Select degraded meshes to drop permanently and re-run:'))}</div>
                              <div class="drop-picker-list">
                                ${droppableMeshes
                                  .map(
                                    (dm) => `<label class="drop-picker-row">
                                      <input type="checkbox" data-drop-idx="${dm.index}" ${state.selectedDropMeshes.has(dm.index) ? 'checked' : ''} />
                                      <span>${esc(dm.name)} <code>#${dm.index}</code></span>
                                      <span class="drop-picker-meta tabular">${esc(dm.label)} · ${dm.origTris.toLocaleString()} tris</span>
                                    </label>`
                                  )
                                  .join('')}
                              </div>
                              <button id="applyDropMeshesBtn" type="button" class="btn small primary" ${state.busy || state.selectedDropMeshes.size === 0 ? 'disabled' : ''}>${esc(
                                t(
                                  L,
                                  `Chạy lại & bỏ ${state.selectedDropMeshes.size} vật đã chọn`,
                                  `Re-run & Drop ${state.selectedDropMeshes.size} Selected`
                                )
                              )}</button>
                            </div>`
                          : ''
                      }
                    </div>`
                  : ''
              }
              ${
                res.webBlockingReasons.length
                  ? `<div class="post-warn-box">
                      <strong>${esc(t(L, 'Chưa đạt ngưỡng chuẩn mượt Web (<= 250k tris · <= 250 mesh · <= 30 MB):', 'Above smooth Web target (<= 250k tris · <= 250 meshes · <= 30 MB):'))}</strong>
                      ${res.webBlockingReasons.map(esc).join(' · ')}
                      <div style="margin-top:3px;">${esc(buildPostExportAdvice(L, res, a))}</div>
                    </div>`
                  : res.postHeavy && res.postReasons.length
                    ? `<div class="post-warn-box">
                        <strong>${esc(t(L, 'Lưu ý mật độ hiển thị trên Web:', 'Web rendering density note:'))}</strong>
                        ${res.postReasons.map(esc).join(' · ')}
                        <div style="margin-top:3px;">${esc(buildPostExportAdvice(L, res, a))}</div>
                      </div>`
                    : ''
              }
              ${(() => {
                const allAdj = res.configAdjustments ?? [];
                const warnAdj = allAdj.filter(isWarningConfigAdjustment);
                const infoAdj = allAdj.filter((item) => !isWarningConfigAdjustment(item));
                return `${
                  warnAdj.length > 0
                    ? `<div class="post-warn-box">
                        <strong>${esc(t(L, 'Lưu ý tương thích .ledstudio:', '.ledstudio compatibility notice:'))}</strong>
                        ${warnAdj.map((item) => esc(formatConfigAdjustment(L, item))).join(' · ')}
                      </div>`
                    : ''
                }${
                  infoAdj.length > 0
                    ? `<div class="post-info-box">
                        <strong>${esc(t(L, 'Đã tự điều chỉnh theo ngân sách Web:', 'Auto-tuned for Web budget:'))}</strong>
                        ${infoAdj.map((item) => esc(formatConfigAdjustment(L, item))).join(' · ')}
                      </div>`
                    : ''
                }`;
              })()}
              ${
                res.warnings.length
                  ? `<div style="margin-top:6px;color:var(--warn-text);">${res.warnings.map((w) => esc(formatReportWarning(L, w))).join('<br>')}</div>`
                  : ''
              }
            </div>
          </div>`;
          })()
        : ''
    }

    ${
      state.batchQueue.length > 0
        ? renderBatchQueueHtml(L)
        : a
          ? (() => {
              const triTone: TileTone = a.exceedsWebTriCap ? 'err' : a.totalTris > 250_000 ? 'warn' : 'ok';
              const meshTone: TileTone = a.meshCount > 250 ? 'warn' : 'ok';
              const densityTone: TileTone = a.meshesPerM2 > 1.5 ? 'warn' : 'info';
              const texTone: TileTone = a.maxTexDim >= 4096 ? 'warn' : a.textureCount > 0 ? 'ok' : 'slate';
              const diagItems: string[] = [];
              if (a.totalTris > a.uniqueTris) {
                diagItems.push(
                  t(
                    L,
                    `File gốc có vật thể lặp lại: ${a.uniqueTris.toLocaleString()} tam giác riêng biệt (${a.totalTris.toLocaleString()} tam giác khi tính toàn bộ bản sao).`,
                    `Source file has repeated instances: ${a.uniqueTris.toLocaleString()} unique triangles (${a.totalTris.toLocaleString()} triangles including all copies).`
                  )
                );
              }
              if (a.heavy && a.reasons.length) diagItems.push(...a.reasons);
              if (a.exceedsWebTriCap) {
                diagItems.push(
                  t(
                    L,
                    'Vượt trần 1.500.000 tam giác của Web Importer — chỉ cần dùng preset Chuẩn Web 1 lần để tự đưa vào ngân sách Web.',
                    'Exceeds 1,500,000-triangle Web Importer cap — the default Web 1-Pass preset alone fits it within Web budget.'
                  )
                );
              }
              if (a.hotspots.length) {
                diagItems.push(
                  t(L, 'Điểm nóng polygon: ', 'Polygon hotspots: ') +
                    a.hotspots.slice(0, 3).map((h) => `${h.name} (${h.tris.toLocaleString()} tris)`).join(', ')
                );
              }
              if (a.warnings.length) diagItems.push(...a.warnings);

              const stagePresets: Array<{
                id: StagePresetId;
                tone: TileTone;
                icon: string;
                title: string;
                desc: string;
                tag: string;
              }> = [
                {
                  id: 'web1pass',
                  tone: 'ok',
                  icon: ICONS.sparkles,
                  title: t(L, 'Chuẩn Web 1 lần', 'Web 1-Pass'),
                  desc: t(
                    L,
                    'Dùng 100% ngân sách Web (<= 250k riêng / 2,5M dựng), khóa mặt LED',
                    'Uses 100% of Web budget (<= 250k unique / 2.5M rendered), locks LED faces'
                  ),
                  tag: t(L, 'Khuyên dùng', 'Recommended'),
                },
                {
                  id: 'highDetail',
                  tone: 'info',
                  icon: ICONS.cube,
                  title: t(L, 'Giữ chi tiết cao', 'High Detail'),
                  desc: t(
                    L,
                    'Giữ 80% tam giác gốc (tắt giới hạn Web), tương thích Blender + Web',
                    'Keeps 80% of source tris (no Web cap), Blender + Web compatible'
                  ),
                  tag: '80% · glTF 2.0',
                },
                {
                  id: 'ultraLight',
                  tone: 'warn',
                  icon: ICONS.zap,
                  title: t(L, 'Siêu nhẹ tối đa', 'Ultra Light'),
                  desc: t(
                    L,
                    'Dùng 75% ngân sách Web + texture 1024px + Meshopt (hình có thể thô hơn)',
                    'Uses 75% of Web budget + 1024px textures + Meshopt (coarser geometry)'
                  ),
                  tag: '75% · Meshopt',
                },
              ];

              const sourceDiagBody =
                diagItems.length > 0
                  ? `<section class="diag-card ${a.exceedsWebTriCap ? 'tone-err' : 'tone-warn'}">
                      <div class="diag-head">
                        <span class="tile-icon ${a.exceedsWebTriCap ? 'tone-err' : 'tone-warn'}">${a.exceedsWebTriCap ? ICONS.errCircle : ICONS.warnTriangle}</span>
                        <div>
                          <strong>${esc(t(L, 'Chẩn đoán file gốc (chuẩn Web ALPHA LED Studio)', 'Source File Diagnosis (ALPHA LED Studio Web Readiness)'))}</strong>
                          <ul class="diag-list">${diagItems.map((msg) => `<li>${esc(msg)}</li>`).join('')}</ul>
                        </div>
                      </div>
                    </section>`
                  : `<section class="diag-card tone-ok">
                      <div class="diag-head">
                        <span class="tile-icon tone-ok">${ICONS.checkCircle}</span>
                        <div><strong>${esc(t(L, 'File gốc đạt chuẩn mượt WebGL2 — có thể xuất ngay hoặc nén nhẹ thêm.', 'Source file meets smooth WebGL2 thresholds — export directly or compress further.'))}</strong></div>
                      </div>
                    </section>`;

              return `
      <div class="source-section-label">${esc(t(L, 'Thông số file gốc', 'Source File Metrics'))}</div>
      <section class="stats-bar tabular">
        ${renderStatTileHtml({
          icon: ICONS.triangles,
          tone: triTone,
          label: t(L, 'Tam giác file gốc', 'Source Triangles'),
          value: a.totalTris.toLocaleString(),
          sub:
            a.totalTris > a.uniqueTris
              ? t(L, `${a.uniqueTris.toLocaleString()} riêng biệt`, `${a.uniqueTris.toLocaleString()} unique`)
              : undefined,
          badge: a.exceedsWebTriCap ? t(L, 'Quá trần', 'Over Cap') : a.totalTris > 250_000 ? t(L, 'Cần giảm', 'Heavy') : t(L, 'Đạt Web', 'Web OK'),
        })}
        ${renderStatTileHtml({
          icon: ICONS.grid,
          tone: meshTone,
          label: t(L, 'Mesh riêng / bản sao', 'Unique / Total Nodes'),
          value: `${a.uniqueMeshCount} / ${a.meshCount}`,
          badge: a.meshCount > 250 ? t(L, 'Nên gộp', 'Merge') : t(L, 'Gọn', 'Compact'),
        })}
        ${renderStatTileHtml({
          icon: ICONS.activity,
          tone: 'info',
          label: t(L, 'Mật độ file gốc', 'Source Density'),
          value: a.trisPerM2 > 0 ? `${a.trisPerM2.toLocaleString()}/m²` : '—',
        })}
        ${renderStatTileHtml({
          icon: ICONS.layers,
          tone: densityTone,
          label: t(L, 'Mesh / m² (gốc)', 'Meshes / m² (source)'),
          value: a.meshesPerM2 > 0 ? a.meshesPerM2.toFixed(2) : '—',
          badge: a.meshesPerM2 > 1.5 ? t(L, 'Dày', 'Dense') : undefined,
        })}
        ${renderStatTileHtml({
          icon: ICONS.image,
          tone: texTone,
          label: t(L, 'Texture file gốc', 'Source Textures'),
          value: a.textureCount > 0 ? `${a.textureCount} (${a.maxTexDim}px)` : '0',
          badge: a.maxTexDim >= 4096 ? t(L, '4K Nặng', '4K Heavy') : a.textureCount > 0 ? t(L, 'Ổn', 'OK') : undefined,
        })}
      </section>

      ${
        state.result
          ? `<details class="adv-disclosure source-diag-details">
              <summary class="adv-summary">
                <span>${esc(t(L, 'Chẩn đoán file gốc (trước khi tối ưu)', 'Source File Diagnosis (before optimization)'))}</span>
                <span class="adv-pill tabular">${esc(t(L, `${a.uniqueTris.toLocaleString()} riêng biệt · ${a.totalTris.toLocaleString()} tổng`, `${a.uniqueTris.toLocaleString()} unique · ${a.totalTris.toLocaleString()} total`))}</span>
              </summary>
              <div class="adv-body">${sourceDiagBody}</div>
            </details>`
          : sourceDiagBody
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
              ${ICONS.sparkles}
              <h2>${esc(
                a.isLedstudio
                  ? t(L, 'Mục tiêu tối ưu & Xuất .LEDSTUDIO', 'Optimization Goal & .LEDSTUDIO Export')
                  : t(L, 'Mục tiêu tối ưu & Xuất GLB', 'Optimization Goal & GLB Export')
              )}</h2>
            </div>
          </div>

          <div class="preset-card-grid is-3col" role="group" aria-label="${esc(t(L, 'Chế độ tối ưu 3D', '3D optimization preset'))}">
            ${stagePresets
              .map((c) => {
                const active = state.stagePreset === c.id;
                return `<button type="button" aria-pressed="${active ? 'true' : 'false'}" class="preset-card tone-${c.tone} ${active ? 'is-active' : ''}" data-stage-preset="${c.id}" ${state.busy ? 'disabled' : ''}>
                  <div class="preset-card-top">
                    <span class="tile-icon tone-${c.tone}">${c.icon}</span>
                    <span class="preset-card-tag">${esc(c.tag)}</span>
                  </div>
                  <div class="preset-card-title">${esc(c.title)}</div>
                  <div class="preset-card-desc">${esc(c.desc)}</div>
                </button>`;
              })
              .join('')}
          </div>

          <div class="field-group" style="margin-top:12px;">
            <div class="field-label-row">
              <label for="ratioSlider">${esc(
                state.fitWebBudget
                  ? t(L, 'Tỷ lệ ngân sách Web sử dụng', 'Web budget share')
                  : t(L, 'Tỷ lệ tam giác giữ lại (theo file gốc)', 'Target triangle ratio (of source)')
              )}</label>
              <span class="ratio-meta tabular">
                <span class="rec-badge" title="${esc(
                  state.fitWebBudget
                    ? t(L, 'Nhân trực tiếp vào min(ngân sách Web, tam giác gốc) cho cả riêng biệt & dựng hình. Dưới 100% nhẹ hơn nhưng hình có thể thô hơn.', 'Scales min(Web budget, source tris) for both unique & rendered counts. Below 100% is lighter but may look coarser.')
                    : t(L, 'Khi tắt giới hạn Web, tỷ lệ này tính trực tiếp trên tổng tam giác dựng hình của file gốc.', 'With Web budget off, this scales the source rendered triangle count directly.')
                )}">${esc(
                  state.fitWebBudget
                    ? t(L, '100% = đủ ngân sách Web · thấp hơn = nhẹ hơn, dễ thô hơn', '100% = full Web budget · lower = lighter, coarser')
                    : t(L, `Tắt giới hạn Web · gợi ý gốc ${a.recommendedRatioPct}%`, `Web cap off · source hint ${a.recommendedRatioPct}%`)
                )}</span>
                <span id="ratioValLbl" class="ratio-readout tabular">${state.ratioPct}%</span>
              </span>
            </div>
            <input id="ratioSlider" class="range-input" type="range" min="10" max="100" step="5" value="${state.ratioPct}" ${state.busy ? 'disabled' : ''} />
            <div class="preset-row">
              ${[30, 50, 75, 100]
                .map(
                  (p) =>
                    `<button type="button" class="btn small tabular ${state.ratioPct === p ? 'active' : ''}" data-ratio-preset="${p}" ${state.busy ? 'disabled' : ''}>${p}%</button>`
                )
                .join('')}
            </div>
          </div>

          <details id="stageAdvDetails" class="adv-disclosure" ${state.stageAdvOpen ? 'open' : ''}>
            <summary class="adv-summary">
              <span>${esc(t(L, 'Tùy chỉnh nâng cao (Định dạng GLB, Texture, Gộp mesh, Media nhúng)', 'Advanced Settings (GLB Format, Textures, Merge, Embedded Media)'))}</span>
              <span class="adv-pill tabular">${esc(`${state.exportCompat.toUpperCase()} · Tex ${state.texMode}`)}</span>
            </summary>
            <div class="adv-body">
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
                  <div class="toggle-card-desc">${esc(t(L, 'Tự động gộp mesh tĩnh và hội tụ về ngân sách ALPHA LED Studio Web, vẫn khóa mặt hiển thị LED.', 'Automatically merges static geometry and converges within Web caps while keeping LED faces locked.'))}</div>
                </div>
              </label>

              <label class="toggle-card" for="mergeStaticCheck">
                <input id="mergeStaticCheck" type="checkbox" ${state.mergeStatic ? 'checked' : ''} ${state.busy ? 'disabled' : ''} />
                <div class="toggle-card-body">
                  <div class="toggle-card-head">
                    <span>${esc(t(L, 'Gộp mesh tĩnh cùng vật liệu (trừ LED/Anim)', 'Merge static meshes by material (keep LED/Anim)'))}</span>
                    ${a.recommendedMergeStatic ? `<span class="rec-badge">${esc(t(L, 'Khuyến nghị', 'Recommended'))}</span>` : ''}
                  </div>
                  <div class="toggle-card-desc">${esc(t(L, 'Giảm mạnh số lượng mesh con & draw calls để giữ FPS cao trên Web.', 'Reduces sub-mesh draw calls for smooth Web FPS while keeping LED screens separate.'))}</div>
                </div>
              </label>

              <label class="toggle-card" for="preserveInstancesCheck">
                <input id="preserveInstancesCheck" type="checkbox" ${state.preserveInstances ? 'checked' : ''} ${state.busy ? 'disabled' : ''} />
                <div class="toggle-card-body">
                  <div class="toggle-card-head">
                    <span>${esc(t(L, 'Giữ GPU instances (glTF 2.0 chuẩn — LumiStage mới & Blender)', 'Preserve GPU instances (Pure glTF 2.0 — Web & Blender)'))}</span>
                  </div>
                  <div class="toggle-card-desc">${esc(t(L, 'Vật thể lặp lại (>= 3 bản sao như ghế/truss) dùng chung 1 mesh mẫu: file nhỏ 5–10× và giữ chi tiết cao hơn.', 'Repeated objects (>= 3 copies like chairs/trusses) share one prototype mesh: 5–10x smaller GLB.'))}</div>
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
                        <div class="toggle-card-desc">${esc(t(L, 'Nén texture WebP & buffer Meshopt, giữ nguyên 100% khung xương & animation.', 'Compresses WebP textures & Meshopt buffers while preserving 100% skeleton rig & animations.'))}</div>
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
                              ? t(L, 'Chưa tìm thấy FFmpeg/FFprobe. Cài FFmpeg để bật nén video nhúng.', 'FFmpeg/FFprobe not found. Install FFmpeg to enable embedded video compression.')
                              : t(L, 'Nén video trong project.media[] chuẩn WebGL2 H.264/MP4 và tự động scale lại tọa độ crop màn LED.', 'Compresses project.media[] videos to WebGL2 H.264/MP4 and automatically rescales LED screen crop coordinates.')
                        )}</div>
                      </div>
                    </label>
                    ${
                      state.optimizeVideos
                        ? `<div class="field-group" style="display:grid;grid-template-columns:1fr 1fr;gap:8px;margin-top:6px;">
                            <select id="lsVidResSelect" class="field-select" aria-label="${esc(t(L, 'Giới hạn độ phân giải video nhúng', 'Embedded video max resolution'))}" ${state.busy ? 'disabled' : ''}>
                              <option value="1080" ${state.videoMaxHeight === 1080 ? 'selected' : ''}>${esc(t(L, 'Video <= 1080p (30fps)', 'Video <= 1080p (30fps)'))}</option>
                              <option value="720" ${state.videoMaxHeight === 720 ? 'selected' : ''}>${esc(t(L, 'Video <= 720p (Nhẹ)', 'Video <= 720p (Light)'))}</option>
                              <option value="540" ${state.videoMaxHeight === 540 ? 'selected' : ''}>${esc(t(L, 'Video <= 540p (Gọn)', 'Video <= 540p (Compact)'))}</option>
                              <option value="480" ${state.videoMaxHeight === 480 ? 'selected' : ''}>${esc(t(L, 'Video <= 480p (Siêu nhẹ)', 'Video <= 480p (Ultra light)'))}</option>
                              <option value="360" ${state.videoMaxHeight === 360 ? 'selected' : ''}>${esc(t(L, 'Video <= 360p (Nhỏ nhất)', 'Video <= 360p (Smallest)'))}</option>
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
            </div>
          </details>

          <div class="actions-row">
            ${
              a.isLedstudio
                ? `<button id="optimizeBtn" type="button" class="btn primary" ${state.busy || state.updating || !state.webProfile ? 'disabled' : ''} ${!state.webProfile ? `title="${esc(t(L, 'Chưa nạp được cấu hình mặc định từ lõi Rust (get_web_profile)', 'Core Web profile failed to load (get_web_profile)'))}"` : ''}>${ICONS.exportGlb}<span>${esc(t(L, 'Tối ưu & Xuất .LEDSTUDIO...', 'Optimize & Export .LEDSTUDIO...'))}</span></button>
                   <button id="optimizeGlbBtn" type="button" class="btn" ${state.busy || state.updating || !state.webProfile ? 'disabled' : ''} ${!state.webProfile ? `title="${esc(t(L, 'Chưa nạp được cấu hình mặc định từ lõi Rust (get_web_profile)', 'Core Web profile failed to load (get_web_profile)'))}"` : ''}>${esc(t(L, 'Chỉ xuất .GLB...', 'Export .GLB Only...'))}</button>`
                : `<button id="optimizeBtn" type="button" class="btn primary" ${state.busy || state.updating || !state.webProfile ? 'disabled' : ''} ${!state.webProfile ? `title="${esc(t(L, 'Chưa nạp được cấu hình mặc định từ lõi Rust (get_web_profile)', 'Core Web profile failed to load (get_web_profile)'))}"` : ''}>${ICONS.exportGlb}<span>${esc(t(L, 'Tối ưu & Xuất .GLB...', 'Optimize & Export .GLB...'))}</span></button>`
            }
          </div>
        </div>
      </section>
      `;
            })()
          : v
            ? renderVideoWorkspaceHtml(L, v)
            : renderEmptyHomeExtrasHtml(L)
    }
  `;

  wireEvents();
  syncTourOverlay(true);
  const updDlg = getUpdateDialog();
  const activeDialogVersion =
    state.updateDialogMode === 'whats-new'
      ? state.whatsNew?.version
      : state.update?.latest;
  if (
    state.updateDialogOpen &&
    updDlg?.open &&
    (updDlg.dataset.renderedLang !== state.lang ||
      updDlg.dataset.renderedVersion !== activeDialogVersion ||
      updDlg.dataset.renderedMode !== state.updateDialogMode)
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
  document.getElementById('tourHelpBtn')?.addEventListener('click', (ev) => {
    launchOnboardingTour(ev.currentTarget as HTMLElement);
  });
  document.getElementById('homeStartTourBtn')?.addEventListener('click', (ev) => {
    launchOnboardingTour(ev.currentTarget as HTMLElement);
  });
  document.getElementById('homeOpenWebBtn')?.addEventListener('click', () => {
    void invoke('open_led_studio_web').catch((err) => {
      state.errorMsg = String(err);
      render();
    });
  });
  document.getElementById('homeStartBridgeBtn')?.addEventListener('click', () => {
    void toggleWebBridge();
  });
  document.getElementById('updateBtn')?.addEventListener('click', () => {
    openUpdateDialog();
  });
  document.getElementById('webBridgeBtn')?.addEventListener('click', () => {
    void toggleWebBridge();
  });
  document.getElementById('autostartBtn')?.addEventListener('click', () => {
    void toggleAutostart();
  });
  document.getElementById('openWebStudioBtn')?.addEventListener('click', () => {
    void invoke('open_led_studio_web').catch((err) => {
      state.errorMsg = String(err);
      render();
    });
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
    const nextVal = Number(slider.value);
    if (Number.isFinite(nextVal) && nextVal > 0) state.ratioPct = nextVal;
    state.stagePreset = 'custom';
    if (lbl) lbl.textContent = `${state.ratioPct}%`;
    document.querySelectorAll<HTMLButtonElement>('[data-ratio-preset]').forEach((btn) => {
      const preset = Number(btn.dataset.ratioPreset);
      btn.classList.toggle('active', preset === state.ratioPct);
    });
    document.querySelectorAll<HTMLButtonElement>('[data-stage-preset]').forEach((btn) => {
      btn.classList.remove('is-active');
      btn.setAttribute('aria-pressed', 'false');
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-ratio-preset]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const nextVal = Number(btn.dataset.ratioPreset);
      if (Number.isFinite(nextVal) && nextVal > 0) state.ratioPct = nextVal;
      state.stagePreset = 'custom';
      render();
    });
  });

  const compatSelect = document.getElementById('compatSelect') as HTMLSelectElement | null;
  compatSelect?.addEventListener('change', () => {
    const nextCompat = compatSelect.value as typeof state.exportCompat;
    if (nextCompat === 'auto' || nextCompat === 'universal' || nextCompat === 'meshopt') {
      state.exportCompat = nextCompat;
    }
    state.stagePreset = 'custom';
    render();
  });

  const texSelect = document.getElementById('texSelect') as HTMLSelectElement | null;
  texSelect?.addEventListener('change', () => {
    const nextTex = texSelect.value as typeof state.texMode;
    if (nextTex === '2048' || nextTex === '1024' || nextTex === 'keep' || nextTex === 'strip') {
      state.texMode = nextTex;
    }
    state.stagePreset = 'custom';
    render();
  });

  const fitWebBudgetCheck = document.getElementById('fitWebBudgetCheck') as HTMLInputElement | null;
  fitWebBudgetCheck?.addEventListener('change', () => {
    state.fitWebBudget = fitWebBudgetCheck.checked;
    state.stagePreset = 'custom';
    render();
  });

  const mergeStaticCheck = document.getElementById('mergeStaticCheck') as HTMLInputElement | null;
  mergeStaticCheck?.addEventListener('change', () => {
    state.mergeStatic = mergeStaticCheck.checked;
    state.stagePreset = 'custom';
    render();
  });

  const preserveInstancesCheck = document.getElementById('preserveInstancesCheck') as HTMLInputElement | null;
  preserveInstancesCheck?.addEventListener('change', () => {
    state.preserveInstances = preserveInstancesCheck.checked;
    state.stagePreset = 'custom';
    render();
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
    state.videoMaxHeight = normalizeVideoMaxHeight(Number(lsVidResSelect.value));
  });

  const lsVidStripAudioCheck = document.getElementById('lsVidStripAudioCheck') as HTMLInputElement | null;
  lsVidStripAudioCheck?.addEventListener('change', () => {
    state.videoStripAudio = lsVidStripAudioCheck.checked;
  });

  document.getElementById('optimizeVideoBtn')?.addEventListener('click', () => {
    void runVideoOptimize();
  });

  document.getElementById('openBatchBtn')?.addEventListener('click', () => {
    void browseInputFile(true);
  });
  document.getElementById('addBatchBtn')?.addEventListener('click', () => {
    void browseInputFile(true);
  });
  document.getElementById('exitBatchBtn')?.addEventListener('click', () => {
    if (state.batchRunning) return;
    state.batchQueue = [];
    render();
  });
  document.getElementById('clearBatchBtn')?.addEventListener('click', () => {
    if (state.batchRunning) return;
    state.batchQueue = [];
    render();
  });
  document.getElementById('batchOutDirBtn')?.addEventListener('click', () => {
    void pickBatchOutputDir();
  });
  document.getElementById('batchResetOutDirBtn')?.addEventListener('click', () => {
    state.batchOutDir = null;
    render();
  });
  document.getElementById('runBatchBtn')?.addEventListener('click', () => {
    void runBatchQueue();
  });
  document.getElementById('stopBatchBtn')?.addEventListener('click', () => {
    state.batchCancelRequested = true;
    void cancelJob();
  });
  document.querySelectorAll<HTMLButtonElement>('[data-remove-batch]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const id = btn.dataset.removeBatch;
      state.batchQueue = state.batchQueue.filter((it) => it.id !== id);
      render();
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-inspect-batch]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const p = btn.dataset.inspectBatch;
      if (p) void analyzePath(p);
    });
  });

  document.querySelectorAll<HTMLButtonElement>('[data-reveal-path]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const p = btn.dataset.revealPath;
      if (p) void revealInFolder(p);
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-open-path]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const p = btn.dataset.openPath;
      if (p) void openLocalFile(p);
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-copy-path]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const p = btn.dataset.copyPath;
      if (p) void copyFilePath(p);
    });
  });
  document.getElementById('recompressLighterBtn')?.addEventListener('click', () => {
    stepDownVideoLighter();
  });
  document.getElementById('keepShapeRetryBtn')?.addEventListener('click', () => {
    void runOptimize(state.lastOutputMode, {
      shapeFirst: true,
      reuseOutputPath: state.lastOutputPath ?? undefined,
    });
  });
  document.getElementById('toggleDropPickerBtn')?.addEventListener('click', () => {
    state.dropPickerOpen = !state.dropPickerOpen;
    render();
  });
  document.querySelectorAll<HTMLInputElement>('[data-drop-idx]').forEach((cb) => {
    cb.addEventListener('change', () => {
      const idx = Number(cb.dataset.dropIdx);
      if (!Number.isInteger(idx)) return;
      if (cb.checked) state.selectedDropMeshes.add(idx);
      else state.selectedDropMeshes.delete(idx);
      render();
    });
  });
  document.getElementById('applyDropMeshesBtn')?.addEventListener('click', () => {
    const selected = Array.from(state.selectedDropMeshes).sort((x, y) => x - y);
    if (selected.length === 0) return;
    void runOptimize(state.lastOutputMode, {
      dropMeshes: selected,
      reuseOutputPath: state.lastOutputPath ?? undefined,
    });
  });
  document.getElementById('applyLighterSuggestionBtn')?.addEventListener('click', () => {
    stepDownVideoLighter();
  });

  document.querySelectorAll<HTMLButtonElement>('[data-video-preset]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const id = btn.dataset.videoPreset as VideoPresetId | undefined;
      if (id) {
        applyVideoPreset(id);
        render();
      }
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-stage-preset]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const id = btn.dataset.stagePreset as StagePresetId | undefined;
      if (id) {
        applyStagePreset(id);
        render();
      }
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-target-mb]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const mb = Number(btn.dataset.targetMb);
      if (Number.isFinite(mb) && mb >= 1) {
        state.videoTargetSizeMb = mb;
        state.videoPreset = 'web25';
        render();
      }
    });
  });
  const syncVideoTargetMbDom = (val: number) => {
    state.videoTargetSizeMb = val;
    state.videoPreset = 'web25';
    document.querySelectorAll<HTMLButtonElement>('[data-target-mb]').forEach((btn) => {
      btn.classList.toggle('active', Number(btn.dataset.targetMb) === val);
    });
    const web25Tag = document.querySelector<HTMLElement>('[data-video-preset="web25"] .preset-card-tag');
    if (web25Tag) web25Tag.textContent = `< ${val} MB`;
    if (state.videoAnalysis) {
      const forecast = estimateVideoOutput(state.videoAnalysis);
      const hint = document.querySelector<HTMLElement>('.target-mb-hint');
      if (hint) {
        hint.textContent = t(
          state.lang,
          `Tự động chọn: <= ${forecast.effectiveHeight}p · ~${forecast.effectiveKbps} kbps video`,
          `Auto plan: <= ${forecast.effectiveHeight}p · ~${forecast.effectiveKbps} kbps video`
        );
      }
      const forecastBox = document.getElementById('videoForecastContainer');
      if (forecastBox) {
        forecastBox.innerHTML = renderVideoForecastBoxHtml(state.lang, state.videoAnalysis, forecast);
        document.getElementById('applyLighterSuggestionBtn')?.addEventListener('click', () => {
          stepDownVideoLighter();
        });
      }
    }
  };
  const targetMbInput = document.getElementById('targetMbInput') as HTMLInputElement | null;
  targetMbInput?.addEventListener('input', () => {
    const raw = Number(targetMbInput.value);
    if (!Number.isFinite(raw) || raw <= 0) return;
    syncVideoTargetMbDom(Math.max(2, Math.min(1000, Math.round(raw))));
  });
  targetMbInput?.addEventListener('change', () => {
    const val = Math.max(2, Math.min(1000, Math.round(Number(targetMbInput.value) || 24)));
    targetMbInput.value = String(val);
    syncVideoTargetMbDom(val);
  });

  const videoAdvDetails = document.getElementById('videoAdvDetails') as HTMLDetailsElement | null;
  videoAdvDetails?.addEventListener('toggle', () => {
    state.videoAdvOpen = videoAdvDetails.open;
  });
  const stageAdvDetails = document.getElementById('stageAdvDetails') as HTMLDetailsElement | null;
  stageAdvDetails?.addEventListener('toggle', () => {
    state.stageAdvOpen = stageAdvDetails.open;
  });

  const vidResSelect = document.getElementById('vidResSelect') as HTMLSelectElement | null;
  vidResSelect?.addEventListener('change', () => {
    state.videoMaxHeight = normalizeVideoMaxHeight(Number(vidResSelect.value));
    state.videoPreset = detectVideoPreset();
    render();
  });

  const vidFpsSelect = document.getElementById('vidFpsSelect') as HTMLSelectElement | null;
  vidFpsSelect?.addEventListener('change', () => {
    const val = Number(vidFpsSelect.value);
    state.videoMaxFps = val === 60 ? 60 : val === 0 ? 0 : 30;
    render();
  });

  const vidCrfSelect = document.getElementById('vidCrfSelect') as HTMLSelectElement | null;
  vidCrfSelect?.addEventListener('change', () => {
    state.videoCrf = normalizeVideoCrf(Number(vidCrfSelect.value));
    state.videoTargetSizeMb = null;
    state.videoPreset = detectVideoPreset();
    render();
  });

  const vidCodecSelect = document.getElementById('vidCodecSelect') as HTMLSelectElement | null;
  vidCodecSelect?.addEventListener('change', () => {
    state.videoCodec = vidCodecSelect.value === 'vp9' ? 'vp9' : 'h264';
    render();
  });

  const vidStripAudioCheck = document.getElementById('vidStripAudioCheck') as HTMLInputElement | null;
  vidStripAudioCheck?.addEventListener('change', () => {
    state.videoStripAudio = vidStripAudioCheck.checked;
    render();
  });

  const vidHwAccelCheck = document.getElementById('vidHwAccelCheck') as HTMLInputElement | null;
  vidHwAccelCheck?.addEventListener('change', () => {
    state.videoHwAccel = vidHwAccelCheck.checked;
    render();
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
    if (changed && !state.busy && !state.batchRunning && !state.passwordPrompt) {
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

async function toggleAutostart(): Promise<void> {
  if (state.autostartBusy || !state.autostart?.supported) return;
  state.autostartBusy = true;
  render();
  try {
    state.autostart = await invoke<AutostartStatus>('set_autostart_enabled_cmd', {
      enabled: !state.autostart.enabled,
    });
  } catch (err) {
    state.errorMsg = String(err);
  } finally {
    state.autostartBusy = false;
    render();
  }
}

async function boot() {
  bindSystemThemeListeners(() => state.theme);
  void syncNativeWindowTheme(state.theme, () => state.theme);
  wireUpdateDialog();

  // Attach open-file listener before get_capabilities flips frontend_ready on the Rust side.
  try {
    await listen<string>('open-file', (ev) => {
      if (!ev.payload) return;
      if (state.busy || state.batchRunning || state.updating) {
        const fileName = ev.payload.split(/[/\\]/).pop() || ev.payload;
        state.errorMsg = t(
          state.lang,
          `Đang xử lý tác vụ hiện tại — hãy chờ xong hoặc hủy trước khi mở "${fileName}".`,
          `A task is currently in progress — wait for it to finish or cancel before opening "${fileName}".`
        );
        render();
        return;
      }
      void analyzePath(ev.payload);
    });
  } catch (err) {
    console.debug('open-file listener skipped:', err);
  }

  let capsLoaded = false;
  try {
    state.caps = await invoke<Capabilities>('get_capabilities');
    capsLoaded = true;
  } catch (err) {
    console.debug('get_capabilities unavailable, using fallback:', err);
    state.caps = {
      version: '1.7.0',
      supportedExtensions: ['.glb', '.gltf', '.fbx', '.obj', '.ledstudio'],
      cpuThreads: 4,
      initialFile: null,
    };
  }
  if (capsLoaded && state.caps?.version) {
    initPostUpdateTracking(state.caps.version);
  }
  try {
    const wp = await invoke<WebProfileInfo>('get_web_profile');
    state.webProfile = wp.profile;
    state.webProfileVersion = wp.version;
    state.webProfileError = '';
    applyStagePreset('web1pass');
  } catch (err) {
    state.webProfile = null;
    state.webProfileVersion = null;
    state.webProfileError = String(err);
    state.errorMsg = t(
      state.lang,
      `Không nạp được cấu hình mặc định từ lõi Rust (get_web_profile): ${state.webProfileError}. Đã tạm khóa xuất 3D để tránh sai lệch tỷ lệ.`,
      `Failed to load default Web profile from Rust core (get_web_profile): ${state.webProfileError}. 3D export is disabled to avoid corrupting ratios.`
    );
  }
  render();
  if (!state.caps?.initialFile) {
    maybeShowWhatsNewDialog();
  }

  const rerenderForFfmpegStatus = () => {
    if (state.busy || state.batchRunning || state.passwordPrompt) {
      return;
    }
    if (!state.analysis && !state.videoAnalysis) {
      render();
      return;
    }
    if (!state.analysis?.isLedstudio || state.analysis.videoCount <= 0) {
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

  // Sync Web Bridge status (Default ON unless user explicitly disabled it via '0')
  const bridgeInit = invoke<BridgeStatusSnapshot>('get_bridge_status')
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

  const autostartInit = invoke<AutostartStatus>('get_autostart_status_cmd')
    .then((as) => {
      state.autostart = as;
      render();
    })
    .catch((err) => console.debug('get_autostart_status_cmd skipped:', err));

  void listen<AutostartStatus>('autostart-changed', (ev) => {
    state.autostart = ev.payload;
    if (!state.busy && !state.batchRunning && !state.passwordPrompt) {
      render();
    }
  }).catch((err) => console.debug('autostart-changed listener skipped:', err));

  void Promise.allSettled([bridgeInit, autostartInit]).then(() => {
    window.setTimeout(() => {
      maybeStartOnboardingTour();
    }, 350);
  });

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
      }
      rerenderForFfmpegStatus();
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
        if (pendingManualUpgradeFrom !== undefined) {
          pendingManualUpgradeFrom = undefined;
          if (capsLoaded && state.caps?.version) {
            saveLastSeenVersion(state.caps.version);
          }
        }
        if (!state.busy && !state.batchRunning && !state.passwordPrompt) {
          render();
          maybeAutoShowUpdateDialog();
        }
        return;
      }

      if (!capsLoaded || !state.caps?.version) return;
      const curVer = state.caps.version;
      if (compareSemver(u.latest, curVer) === 0) {
        if (pendingManualUpgradeFrom !== undefined && !state.whatsNewShown) {
          state.whatsNew = {
            version: curVer,
            fromVersion: pendingManualUpgradeFrom,
            notes: u.notes,
          };
          pendingManualUpgradeFrom = undefined;
          if (!state.caps.initialFile || state.analysis || state.videoAnalysis) {
            maybeShowWhatsNewDialog();
          }
        } else if (state.whatsNew && !state.whatsNew.notes.trim() && u.notes.trim()) {
          state.whatsNew = { ...state.whatsNew, notes: u.notes };
          if (state.updateDialogOpen && state.updateDialogMode === 'whats-new') {
            syncUpdateDialog();
          }
        }
      } else if (pendingManualUpgradeFrom !== undefined) {
        // Running a version ahead of the published manifest (e.g. local build): do not show mismatched notes.
        pendingManualUpgradeFrom = undefined;
        saveLastSeenVersion(curVer);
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
        if (state.busy || state.batchRunning || state.updating) return;
        const paths = (event.payload.paths ?? []).filter(Boolean);
        if (paths.length > 1 || (paths.length === 1 && state.batchQueue.length > 0)) {
          addPathsToBatch(paths);
        } else if (paths[0]) {
          void analyzePath(paths[0]);
        }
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
