/**
 * The console's display map: where each display sits on the Windows desktop, drawn to scale,
 * with interactive drag-and-drop snapping, overlap prevention, contiguity validation, and
 * keyboard arrow nudging.
 */
import type { ArrangeDisplayItem, DisplayDevice } from '../../lib/api';

export interface Tile {
  id: string;
  /** The host's Windows device id used when submitting an arrangement. */
  deviceId: string;
  /** Its number on the map and in the list, from 1. */
  index: number;
  name: string;
  /** Place and size on the map, in percent of the map. */
  left: number;
  top: number;
  width: number;
  height: number;
  /** Desktop coordinates in physical pixels (present when `spatial` is true). */
  x: number;
  y: number;
  pxWidth: number;
  pxHeight: number;
  /** "3840 × 2160 · 120 Hz", or empty when Windows did not report the mode. */
  mode: string;
  /** "150%", or empty. */
  scale: string;
  primary: boolean;
  /** `null` when the display has no HDR. */
  hdr: 'on' | 'off' | null;
  virtual: boolean;
  /** The display a stream is set to use. */
  target: boolean;
  /** Where it sits: "Primary display" or "Right of Studio Display". */
  place: string;
}

export interface Topology {
  /** False when Windows did not report every display's place: the tiles then stand in a row, in order. */
  spatial: boolean;
  /** Width over height of the map. */
  ratio: number;
  /** Desktop bounding box in physical pixels (for translating pointer drags to pixel deltas). */
  bounds: { minX: number; minY: number; spanX: number; spanY: number };
  tiles: Tile[];
}

export interface Box {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface LayoutBox extends Box {
  id: string;
  deviceId: string;
  primary: boolean;
}

/** Distance in physical desktop pixels within which edges and centers snap magnetically. */
export const SNAP_THRESHOLD_PX = 140;
/** Default keyboard arrow nudge step in physical pixels. */
export const NUDGE_STEP_PX = 80;
/** Coarse keyboard nudge step (Shift+Arrow) in physical pixels. */
export const NUDGE_COARSE_PX = 240;

const finite = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value);

function boxOf(display: DisplayDevice): Box | null {
  const { x, y, width, height } = display;
  return finite(x) && finite(y) && finite(width) && finite(height) && width > 0 && height > 0 ? { x, y, width, height } : null;
}

export function displayIdOf(display: DisplayDevice, index: number): string {
  return display.device_id || display.display_name || String(index);
}

/** "3840 × 2160 · 120 Hz"; the refresh is left out when Windows reports none. */
export function modeText(display: Pick<DisplayDevice, 'width' | 'height' | 'refresh'>): string {
  if (!finite(display.width) || !finite(display.height) || display.width <= 0 || display.height <= 0) return '';
  const size = `${display.width} × ${display.height}`;
  return finite(display.refresh) && display.refresh > 1 ? `${size} · ${display.refresh} Hz` : size;
}

/** Whether the saved name or id of a stream's display means this display, as the host matches it. */
export function isTarget(display: DisplayDevice, target: string | undefined): boolean {
  const wanted = target?.trim().toLowerCase();
  if (!wanted) return false;
  return [display.device_id, display.display_name].some((value) => value?.toLowerCase() === wanted);
}

/** Where `box` sits from `anchor`, by the larger distance between their centres. */
export function sideOf(box: Box, anchor: Box): 'Left of' | 'Right of' | 'Above' | 'Below' | 'On top of' {
  const dx = box.x + box.width / 2 - (anchor.x + anchor.width / 2);
  const dy = box.y + box.height / 2 - (anchor.y + anchor.height / 2);
  if (dx === 0 && dy === 0) return 'On top of';
  if (Math.abs(dx) >= Math.abs(dy)) return dx < 0 ? 'Left of' : 'Right of';
  return dy < 0 ? 'Above' : 'Below';
}

/** Strict interior overlap (sharing an edge does not overlap). */
export function boxesOverlap(a: Box, b: Box): boolean {
  return a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y;
}

/** Shares a non-zero edge segment without overlapping. */
export function boxesTouch(a: Box, b: Box): boolean {
  if (boxesOverlap(a, b)) return false;
  const sharedY = Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y);
  const sharedX = Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x);
  const touchX = (a.x + a.width === b.x || b.x + b.width === a.x) && sharedY > 0;
  const touchY = (a.y + a.height === b.y || b.y + b.height === a.y) && sharedX > 0;
  return touchX || touchY;
}

/** Whether every display belongs to a single edge-connected component. */
export function isContiguous(boxes: readonly Box[]): boolean {
  if (boxes.length <= 1) return true;
  const visited = new Set<number>([0]);
  const queue = [0];
  while (queue.length > 0) {
    const i = queue.shift() as number;
    for (let j = 0; j < boxes.length; j++) {
      if (!visited.has(j) && boxesTouch(boxes[i] as Box, boxes[j] as Box)) {
        visited.add(j);
        queue.push(j);
      }
    }
  }
  return visited.size === boxes.length;
}

/** Extract editable layout boxes when every display has reported spatial geometry. */
export function boxesFromDisplays(displays: readonly DisplayDevice[]): LayoutBox[] | null {
  if (displays.length === 0) return [];
  const result: LayoutBox[] = [];
  for (let i = 0; i < displays.length; i++) {
    const display = displays[i] as DisplayDevice;
    const box = boxOf(display);
    if (!box) return null;
    result.push({
      id: displayIdOf(display, i),
      deviceId: display.device_id,
      x: Math.round(box.x),
      y: Math.round(box.y),
      width: Math.round(box.width),
      height: Math.round(box.height),
      primary: display.primary === true,
    });
  }
  return result;
}

/** Shift all boxes so the primary display sits at `(0, 0)`. */
export function normalizeOrigin(boxes: readonly LayoutBox[]): LayoutBox[] {
  if (boxes.length === 0) return [];
  const primary = boxes.find((b) => b.primary) ?? (boxes[0] as LayoutBox);
  const ox = Math.round(primary.x);
  const oy = Math.round(primary.y);
  return boxes.map((box) => ({
    ...box,
    x: Math.round(box.x) - ox,
    y: Math.round(box.y) - oy,
  }));
}

/** Designate `id` as primary and re-anchor coordinates so it sits at `(0, 0)`. */
export function setPrimaryBox(boxes: readonly LayoutBox[], id: string): LayoutBox[] {
  if (!boxes.some((b) => b.id === id)) return boxes.map((b) => ({ ...b }));
  return normalizeOrigin(boxes.map((b) => ({ ...b, primary: b.id === id })));
}

/** Snap an edge-aligned coordinate to nearby reference stops (start, center, end). */
function snapAxis(value: number, size: number, anchors: readonly { start: number; size: number }[], threshold: number): number {
  let best = value;
  let bestDist = threshold + 1;
  for (const a of anchors) {
    const stops = [
      a.start,
      a.start + a.size - size,
      a.start + Math.round((a.size - size) / 2),
    ];
    for (const stop of stops) {
      const dist = Math.abs(value - stop);
      if (dist < bestDist) {
        bestDist = dist;
        best = stop;
      }
    }
  }
  return best;
}

/**
 * Snap `movingId` near `(rawX, rawY)` to a guaranteed non-overlapping, edge-contiguous
 * position relative to the remaining displays.
 */
export function snapBox(
  movingId: string,
  rawX: number,
  rawY: number,
  boxes: readonly LayoutBox[],
  threshold = SNAP_THRESHOLD_PX,
): { x: number; y: number; snapped: boolean } {
  const moving = boxes.find((b) => b.id === movingId);
  if (!moving) return { x: Math.round(rawX), y: Math.round(rawY), snapped: false };
  const others = boxes.filter((b) => b.id !== movingId);
  if (others.length === 0) return { x: Math.round(rawX), y: Math.round(rawY), snapped: false };

  const rx = Math.round(rawX);
  const ry = Math.round(rawY);
  const w = moving.width;
  const h = moving.height;

  // Generate candidate positions touching each of the 4 sides of every other display.
  // Each candidate stays clamped so it shares at least 1 px of edge with the anchor,
  // magnetically snapping corners & centers along the parallel axis.
  type Candidate = { x: number; y: number; dist: number };
  const picked: { best: Candidate | null } = { best: null };
  const xAnchors = others.map((o) => ({ start: o.x, size: o.width }));
  const yAnchors = others.map((o) => ({ start: o.y, size: o.height }));

  const tryCandidate = (cx: number, cy: number, magnetic = false) => {
    const candidate: Box = { x: cx, y: cy, width: w, height: h };
    if (others.some((o) => boxesOverlap(candidate, o))) return;
    if (!others.some((o) => boxesTouch(candidate, o))) return;
    const all = [...others, candidate];
    if (!isContiguous(all)) return;
    // Reward magnetically aligned edges so a snapped stop beats an unaligned clamped coordinate within threshold.
    const dist = Math.hypot(cx - rx, cy - ry) - (magnetic ? threshold : 0);
    if (!picked.best || dist < picked.best.dist) picked.best = { x: cx, y: cy, dist };
  };

  for (const anchor of others) {
    // Clamp parallel axis to preserve >= 1px shared edge segment (prefer >= min(64, dim) when possible).
    const minOverlapY = Math.min(64, h, anchor.height);
    const minOverlapX = Math.min(64, w, anchor.width);
    const clampedY = Math.max(anchor.y - h + minOverlapY, Math.min(anchor.y + anchor.height - minOverlapY, ry));
    const snappedY = Math.max(
      anchor.y - h + 1,
      Math.min(anchor.y + anchor.height - 1, snapAxis(clampedY, h, yAnchors, threshold)),
    );
    const clampedX = Math.max(anchor.x - w + minOverlapX, Math.min(anchor.x + anchor.width - minOverlapX, rx));
    const snappedX = Math.max(
      anchor.x - w + 1,
      Math.min(anchor.x + anchor.width - 1, snapAxis(clampedX, w, xAnchors, threshold)),
    );

    // Left & right of anchor
    tryCandidate(anchor.x - w, snappedY, snappedY !== clampedY);
    tryCandidate(anchor.x - w, clampedY, false);
    tryCandidate(anchor.x + anchor.width, snappedY, snappedY !== clampedY);
    tryCandidate(anchor.x + anchor.width, clampedY, false);
    // Above & below anchor
    tryCandidate(snappedX, anchor.y - h, snappedX !== clampedX);
    tryCandidate(clampedX, anchor.y - h, false);
    tryCandidate(snappedX, anchor.y + anchor.height, snappedX !== clampedX);
    tryCandidate(clampedX, anchor.y + anchor.height, false);

    // Also try exact corner-aligned touches on all 4 sides in case clamped point overlapped a 3rd monitor
    for (const cy of [anchor.y, anchor.y + anchor.height - h, anchor.y + Math.round((anchor.height - h) / 2)]) {
      tryCandidate(anchor.x - w, cy);
      tryCandidate(anchor.x + anchor.width, cy);
    }
    for (const cx of [anchor.x, anchor.x + anchor.width - w, anchor.x + Math.round((anchor.width - w) / 2)]) {
      tryCandidate(cx, anchor.y - h);
      tryCandidate(cx, anchor.y + anchor.height);
    }
  }

  if (picked.best) {
    return {
      x: picked.best.x,
      y: picked.best.y,
      snapped: picked.best.x !== rx || picked.best.y !== ry,
    };
  }
  return { x: moving.x, y: moving.y, snapped: true };
}

/**
 * Move `movingId` by `(dx, dy)` via keyboard nudging, automatically snapping around
 * overlaps or across sides while keeping the layout contiguous and primary at `(0, 0)`.
 */
export function nudgeBox(movingId: string, dx: number, dy: number, boxes: readonly LayoutBox[]): LayoutBox[] {
  const moving = boxes.find((b) => b.id === movingId);
  if (!moving || boxes.length <= 1) return boxes.map((b) => ({ ...b }));

  // Try direct step first with zero magnetic pull so arrow-key steps stay exact and predictable.
  let next = snapBox(movingId, moving.x + dx, moving.y + dy, boxes, 0);
  if (next.x === moving.x && next.y === moving.y && (dx !== 0 || dy !== 0)) {
    // Stepping directly into an obstructing neighbor: jump past the opposite edge of the
    // remaining displays in the pressed direction so horizontal arrows never teleport vertically.
    const others = boxes.filter((b) => b.id !== movingId);
    let jumpX = moving.x;
    let jumpY = moving.y;
    if (dx < 0) {
      jumpX = Math.min(...others.map((o) => o.x)) - moving.width;
    } else if (dx > 0) {
      jumpX = Math.max(...others.map((o) => o.x + o.width));
    } else if (dy < 0) {
      jumpY = Math.min(...others.map((o) => o.y)) - moving.height;
    } else if (dy > 0) {
      jumpY = Math.max(...others.map((o) => o.y + o.height));
    }
    next = snapBox(movingId, jumpX, jumpY, boxes, SNAP_THRESHOLD_PX);
  }
  const updated = boxes.map((b) => (b.id === movingId ? { ...b, x: next.x, y: next.y } : { ...b }));
  return normalizeOrigin(updated);
}

/** Validate a draft arrangement; returns an error message or `null` when valid. */
export function validateBoxes(boxes: readonly LayoutBox[]): string | null {
  if (boxes.length === 0) return 'No active displays to arrange.';
  const primaries = boxes.filter((b) => b.primary);
  if (primaries.length !== 1) return 'Choose one primary display.';
  const primary = primaries[0] as LayoutBox;
  if (primary.x !== 0 || primary.y !== 0) return 'Primary display must sit at (0, 0).';
  for (let i = 0; i < boxes.length; i++) {
    for (let j = i + 1; j < boxes.length; j++) {
      if (boxesOverlap(boxes[i] as Box, boxes[j] as Box)) {
        return 'Displays cannot overlap.';
      }
    }
  }
  if (!isContiguous(boxes)) return 'Displays must touch along an edge without gaps.';
  return null;
}

/** Whether `draft` differs in position or primary selection from `initial`. */
export function arrangementChanged(initial: readonly LayoutBox[], draft: readonly LayoutBox[]): boolean {
  if (initial.length !== draft.length) return true;
  return draft.some((box) => {
    const orig = initial.find((o) => o.id === box.id);
    return !orig || orig.x !== box.x || orig.y !== box.y || orig.primary !== box.primary;
  });
}

/** Convert normalized layout boxes into the `POST /api/display/arrange` payload. */
export function toArrangePayload(boxes: readonly LayoutBox[]): ArrangeDisplayItem[] {
  return normalizeOrigin(boxes).map((box) => ({
    device_id: box.deviceId,
    x: box.x,
    y: box.y,
    primary: box.primary,
  }));
}

/** Apply draft box positions/primary flags onto a list of `DisplayDevice` entries for preview rendering. */
export function applyBoxesToDisplays(
  displays: readonly DisplayDevice[],
  boxes: readonly LayoutBox[],
): DisplayDevice[] {
  const byId = new Map(boxes.map((b) => [b.id, b]));
  return displays.map((display, index) => {
    const override = byId.get(displayIdOf(display, index));
    if (!override) return display;
    return {
      ...display,
      x: override.x,
      y: override.y,
      primary: override.primary,
    };
  });
}

/** The map of the displays the host lists; `target` is the display a stream is set to use. */
export function topology(displays: readonly DisplayDevice[], target?: string): Topology {
  const boxes = displays.map(boxOf);
  const spatial = displays.length > 0 && boxes.every((box) => box !== null);
  // Without every place, equal tiles in the order Windows lists them.
  const placed: Box[] = spatial
    ? (boxes as Box[])
    : displays.map((_display, index) => ({ x: index * 1920, y: 0, width: 1920, height: 1080 }));
  const minX = placed.length ? Math.min(...placed.map((box) => box.x)) : 0;
  const minY = placed.length ? Math.min(...placed.map((box) => box.y)) : 0;
  const maxX = Math.max(1, ...placed.map((box) => box.x + box.width - minX));
  const maxY = Math.max(1, ...placed.map((box) => box.y + box.height - minY));
  const names = displays.map((display, index) => display.friendly_name?.trim() || `Display ${index + 1}`);
  const anchorIndex = Math.max(0, displays.findIndex((display) => display.primary));
  const anchor = placed[anchorIndex];
  const tiles = displays.map((display, index): Tile => {
    const box = placed[index] as Box;
    const first = index === anchorIndex;
    let place = display.primary ? 'Primary display' : '';
    if (!first && anchor) place = spatial ? `${sideOf(box, anchor)} ${names[anchorIndex]}` : '';
    return {
      id: displayIdOf(display, index),
      deviceId: display.device_id,
      index: index + 1,
      name: names[index] as string,
      left: ((box.x - minX) / maxX) * 100,
      top: ((box.y - minY) / maxY) * 100,
      width: (box.width / maxX) * 100,
      height: (box.height / maxY) * 100,
      x: Math.round(box.x),
      y: Math.round(box.y),
      pxWidth: Math.round(box.width),
      pxHeight: Math.round(box.height),
      mode: modeText(display),
      scale: finite(display.scale) && display.scale > 0 ? `${display.scale}%` : '',
      primary: display.primary,
      hdr: display.hdr_supported ? (display.hdr_enabled ? 'on' : 'off') : null,
      virtual: display.virtual === true,
      target: isTarget(display, target),
      place,
    };
  });
  return { spatial, ratio: maxX / maxY, bounds: { minX, minY, spanX: maxX, spanY: maxY }, tiles };
}

/** One sentence for a display, as a screen reader hears it. */
export function describe(tile: Tile): string {
  return [
    tile.name,
    tile.mode.replace(' · ', ' at '),
    tile.scale && `${tile.scale} scale`,
    tile.hdr && `HDR ${tile.hdr}`,
    tile.virtual ? 'virtual display' : '',
    tile.place && tile.place.toLowerCase(),
    tile.target ? 'streams to this device' : '',
  ]
    .filter(Boolean)
    .join(', ');
}
