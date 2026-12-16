import { Lang, t } from './i18n';

export const TOUR_SEEN_KEY = 'alpha-mesh-opt:bridge-tour-seen-v1';

export interface TourStepDef {
  id: string;
  selector: string;
  titleVi: string;
  titleEn: string;
  bodyVi: string;
  bodyEn: string;
}

export interface TourOptions {
  getLang: () => Lang;
  steps: TourStepDef[];
  restoreFocusTo?: HTMLElement | null;
  onFinish?: () => void;
}

function escHtml(value: unknown): string {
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

export function hasSeenTour(): boolean {
  try {
    return localStorage.getItem(TOUR_SEEN_KEY) === '1';
  } catch {
    return false;
  }
}

export function markTourSeen(): void {
  try {
    localStorage.setItem(TOUR_SEEN_KEY, '1');
  } catch {
    // Ignore storage restriction.
  }
}

interface ActiveTourState {
  options: TourOptions;
  steps: TourStepDef[];
  index: number;
  renderedLang: Lang | null;
  renderedStepId: string | null;
  backdropEl: HTMLDivElement;
  spotlightEl: HTMLDivElement;
  popoverEl: HTMLElement;
  rafId: number;
  onKeyDown: (ev: KeyboardEvent) => void;
  onViewportChange: () => void;
}

let activeTour: ActiveTourState | null = null;

function isElementVisible(el: HTMLElement | null): el is HTMLElement {
  if (!el) return false;
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0;
}

function resolveAvailableSteps(steps: TourStepDef[]): TourStepDef[] {
  return steps.filter((step) => isElementVisible(document.querySelector<HTMLElement>(step.selector)));
}

function supportsPopoverApi(el: HTMLElement): boolean {
  return (
    typeof HTMLElement !== 'undefined' &&
    Object.prototype.hasOwnProperty.call(HTMLElement.prototype, 'popover') &&
    typeof (el as HTMLElement & { showPopover?: () => void }).showPopover === 'function'
  );
}

function setAppInert(inert: boolean): void {
  const main = document.getElementById('app');
  if (main && 'inert' in main) {
    (main as HTMLElement & { inert: boolean }).inert = inert;
  }
}

function positionCurrentStep(): void {
  if (!activeTour) return;
  const step = activeTour.steps[activeTour.index];
  if (!step) {
    closeOnboardingTour(false);
    return;
  }
  const target = document.querySelector<HTMLElement>(step.selector);
  if (!isElementVisible(target)) {
    return;
  }

  const rect = target.getBoundingClientRect();
  const pad = step.selector === '#dropZone' ? 4 : 6;
  const vw = window.innerWidth;
  const vh = window.innerHeight;

  const spotLeft = Math.max(4, rect.left - pad);
  const spotTop = Math.max(4, rect.top - pad);
  const spotWidth = Math.min(vw - spotLeft - 4, rect.width + pad * 2);
  const spotHeight = Math.min(vh - spotTop - 4, rect.height + pad * 2);

  const spot = activeTour.spotlightEl;
  spot.style.left = `${Math.round(spotLeft)}px`;
  spot.style.top = `${Math.round(spotTop)}px`;
  spot.style.width = `${Math.round(Math.max(24, spotWidth))}px`;
  spot.style.height = `${Math.round(Math.max(24, spotHeight))}px`;

  const pop = activeTour.popoverEl;
  const popRect = pop.getBoundingClientRect();
  const popW = popRect.width || 340;
  const popH = popRect.height || 180;
  const margin = 12;
  const gap = 12;

  let placement: 'bottom' | 'top' = 'bottom';
  let top = spotTop + spotHeight + gap;
  if (top + popH > vh - margin) {
    const aboveTop = spotTop - popH - gap;
    if (aboveTop >= margin) {
      placement = 'top';
      top = aboveTop;
    } else {
      // Target spans a large vertical section (e.g. dropZone on short viewports):
      // pin cleanly near bottom edge of viewport without obscuring topbar controls.
      placement = 'bottom';
      top = Math.max(margin, Math.min(vh - popH - margin, spotTop + Math.min(spotHeight, 120) + gap));
    }
  }

  const targetCenterX = spotLeft + spotWidth / 2;
  let left = targetCenterX - popW / 2;
  left = Math.max(margin, Math.min(vw - popW - margin, left));

  pop.style.left = `${Math.round(left)}px`;
  pop.style.top = `${Math.round(top)}px`;
  pop.dataset.placement = placement;

  const arrow = pop.querySelector<HTMLElement>('.tour-arrow');
  if (arrow) {
    const arrowX = Math.max(18, Math.min(popW - 18, targetCenterX - left));
    arrow.style.left = `${Math.round(arrowX)}px`;
  }
}

function renderCurrentStep(moveFocus = true): void {
  if (!activeTour) return;
  const { steps, index, popoverEl, options } = activeTour;
  const step = steps[index];
  if (!step) {
    closeOnboardingTour(false);
    return;
  }

  const L = options.getLang();
  activeTour.renderedLang = L;
  activeTour.renderedStepId = step.id;
  const isFirst = index === 0;
  const isLast = index === steps.length - 1;
  const stepCounter = t(L, `Bước ${index + 1} / ${steps.length}`, `Step ${index + 1} / ${steps.length}`);

  const dotsHtml = steps
    .map(
      (_, i) =>
        `<span class="tour-dot${i === index ? ' is-active' : i < index ? ' is-done' : ''}" aria-hidden="true"></span>`
    )
    .join('');

  popoverEl.innerHTML = `
    <div class="tour-arrow" aria-hidden="true"></div>
    <div class="tour-head">
      <span class="tour-step-pill tabular">${escHtml(stepCounter)}</span>
      <button type="button" class="tour-close-btn" data-tour-action="skip" aria-label="${escHtml(t(L, 'Đóng hướng dẫn', 'Close tour'))}" title="${escHtml(t(L, 'Bỏ qua (Esc)', 'Skip (Esc)'))}">×</button>
    </div>
    <h2 id="tourPopoverTitle" class="tour-title">${escHtml(t(L, step.titleVi, step.titleEn))}</h2>
    <p id="tourPopoverBody" class="tour-body">${escHtml(t(L, step.bodyVi, step.bodyEn))}</p>
    <div class="tour-footer">
      <div class="tour-dots" aria-hidden="true">${dotsHtml}</div>
      <div class="tour-actions">
        <button type="button" class="btn small tour-skip-btn" data-tour-action="skip">${escHtml(t(L, 'Bỏ qua', 'Skip'))}</button>
        ${
          !isFirst
            ? `<button type="button" class="btn small" data-tour-action="prev">${escHtml(t(L, 'Trước', 'Back'))}</button>`
            : ''
        }
        <button type="button" class="btn primary small" data-tour-action="next">${escHtml(
          isLast ? t(L, 'Bắt đầu ngay', 'Get Started') : t(L, 'Tiếp theo', 'Next')
        )}</button>
      </div>
    </div>
  `;

  popoverEl.querySelectorAll<HTMLButtonElement>('[data-tour-action]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const action = btn.dataset.tourAction;
      if (action === 'skip') {
        closeOnboardingTour(true);
      } else if (action === 'prev' && activeTour && activeTour.index > 0) {
        activeTour.index -= 1;
        renderCurrentStep(true);
      } else if (action === 'next' && activeTour) {
        if (activeTour.index >= activeTour.steps.length - 1) {
          closeOnboardingTour(true);
        } else {
          activeTour.index += 1;
          renderCurrentStep(true);
        }
      }
    });
  });

  const target = document.querySelector<HTMLElement>(step.selector);
  if (target && typeof target.scrollIntoView === 'function') {
    const r = target.getBoundingClientRect();
    if (r.top < 0 || r.bottom > window.innerHeight) {
      target.scrollIntoView({ block: 'nearest', behavior: 'auto' });
    }
  }

  positionCurrentStep();
  if (moveFocus) {
    popoverEl.querySelector<HTMLButtonElement>('[data-tour-action="next"]')?.focus();
  }
}

export function isTourActive(): boolean {
  return activeTour !== null;
}

export function syncTourOverlay(checkText = false): void {
  if (!activeTour) return;
  const available = resolveAvailableSteps(activeTour.options.steps);
  if (available.length === 0) {
    closeOnboardingTour(false);
    return;
  }
  const currentId = activeTour.steps[activeTour.index]?.id;
  activeTour.steps = available;
  const matchedIdx = currentId ? available.findIndex((s) => s.id === currentId) : 0;
  activeTour.index = matchedIdx >= 0 ? matchedIdx : Math.min(activeTour.index, available.length - 1);
  const nextStep = activeTour.steps[activeTour.index];
  const nextLang = activeTour.options.getLang();
  if (
    checkText &&
    (activeTour.renderedLang !== nextLang || activeTour.renderedStepId !== nextStep?.id)
  ) {
    renderCurrentStep(false);
  } else {
    positionCurrentStep();
  }
}

export function closeOnboardingTour(markSeen = true): void {
  if (!activeTour) return;
  const tour = activeTour;
  activeTour = null;

  if (markSeen) markTourSeen();
  if (tour.rafId) window.cancelAnimationFrame(tour.rafId);
  window.removeEventListener('keydown', tour.onKeyDown, true);
  window.removeEventListener('resize', tour.onViewportChange);
  window.removeEventListener('scroll', tour.onViewportChange, true);

  setAppInert(false);
  try {
    if (supportsPopoverApi(tour.popoverEl) && tour.popoverEl.matches(':popover-open')) {
      (tour.popoverEl as HTMLElement & { hidePopover: () => void }).hidePopover();
    }
  } catch {
    // Ignore hidePopover errors on detached element.
  }
  tour.backdropEl.remove();
  tour.spotlightEl.remove();
  tour.popoverEl.remove();

  if (tour.options.restoreFocusTo && document.contains(tour.options.restoreFocusTo)) {
    tour.options.restoreFocusTo.focus();
  }
  tour.options.onFinish?.();
}

export function startOnboardingTour(options: TourOptions): boolean {
  closeOnboardingTour(false);
  const available = resolveAvailableSteps(options.steps);
  if (available.length === 0) return false;

  const backdropEl = document.createElement('div');
  backdropEl.className = 'tour-backdrop';
  backdropEl.setAttribute('aria-hidden', 'true');

  const spotlightEl = document.createElement('div');
  spotlightEl.className = 'tour-spotlight';
  spotlightEl.setAttribute('aria-hidden', 'true');

  const popoverEl = document.createElement('section');
  popoverEl.id = 'onboardingTourPopover';
  popoverEl.className = 'tour-popover';
  popoverEl.setAttribute('role', 'dialog');
  popoverEl.setAttribute('aria-labelledby', 'tourPopoverTitle');
  popoverEl.setAttribute('aria-describedby', 'tourPopoverBody');
  popoverEl.setAttribute('popover', 'manual');

  document.body.append(backdropEl, spotlightEl, popoverEl);
  setAppInert(true);

  if (supportsPopoverApi(popoverEl)) {
    try {
      (popoverEl as HTMLElement & { showPopover: () => void }).showPopover();
    } catch {
      popoverEl.classList.add('is-fallback-open');
    }
  } else {
    popoverEl.classList.add('is-fallback-open');
  }

  const scheduleReposition = () => {
    if (!activeTour) return;
    if (activeTour.rafId) window.cancelAnimationFrame(activeTour.rafId);
    activeTour.rafId = window.requestAnimationFrame(() => {
      if (!activeTour) return;
      activeTour.rafId = 0;
      positionCurrentStep();
    });
  };

  const onKeyDown = (ev: KeyboardEvent) => {
    if (!activeTour) return;
    if (ev.key === 'Escape') {
      ev.preventDefault();
      ev.stopPropagation();
      closeOnboardingTour(true);
    } else if (ev.key === 'ArrowRight') {
      ev.preventDefault();
      ev.stopPropagation();
      if (activeTour.index >= activeTour.steps.length - 1) {
        closeOnboardingTour(true);
      } else {
        activeTour.index += 1;
        renderCurrentStep(true);
      }
    } else if (ev.key === 'ArrowLeft') {
      ev.preventDefault();
      ev.stopPropagation();
      if (activeTour.index > 0) {
        activeTour.index -= 1;
        renderCurrentStep(true);
      }
    }
  };

  activeTour = {
    options,
    steps: available,
    index: 0,
    renderedLang: null,
    renderedStepId: null,
    backdropEl,
    spotlightEl,
    popoverEl,
    rafId: 0,
    onKeyDown,
    onViewportChange: scheduleReposition,
  };

  window.addEventListener('keydown', onKeyDown, true);
  window.addEventListener('resize', scheduleReposition);
  window.addEventListener('scroll', scheduleReposition, true);

  renderCurrentStep(true);
  return true;
}
