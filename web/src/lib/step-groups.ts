/**
 * Step groups: steps that share a `group` name are drawn in one box, in the
 * editor and on a run, and the box can fold into a single step. This is what
 * the two canvases have in common.
 */

const FOLDED_PREFIX = "group:";
const BOX_PREFIX = "group-box:";

/** The canvas id of a folded group's single step. */
export const foldedId = (name: string): string => FOLDED_PREFIX + name;
/** The canvas id of the box around an unfolded group's steps. */
export const boxId = (name: string): string => BOX_PREFIX + name;

/** Whether a canvas id is a group's (folded step or box), not a real step's. */
export function isGroupId(id: string): boolean {
  return id.startsWith(FOLDED_PREFIX) || id.startsWith(BOX_PREFIX);
}

/** Each group's steps, groups in the order they first appear. */
export function membersByGroup<T>(
  items: T[],
  groupOf: (item: T) => string | null | undefined,
): Map<string, T[]> {
  const out = new Map<string, T[]>();
  for (const item of items) {
    const name = groupOf(item);
    if (!name) continue;
    const list = out.get(name);
    if (list) list.push(item);
    else out.set(name, [item]);
  }
  return out;
}

export interface Rect {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** Space between a box and its steps, and the taller strip its name sits in. */
export const BOX_PAD = 16;
export const BOX_HEADER = 30;

/** The box around some steps: their bounds, padded, with room for the name. */
export function boxAround(rects: Rect[]): Rect {
  const left = Math.min(...rects.map((r) => r.x));
  const top = Math.min(...rects.map((r) => r.y));
  const right = Math.max(...rects.map((r) => r.x + r.width));
  const bottom = Math.max(...rects.map((r) => r.y + r.height));
  return {
    x: left - BOX_PAD,
    y: top - BOX_HEADER,
    width: right - left + 2 * BOX_PAD,
    height: bottom - top + BOX_HEADER + BOX_PAD,
  };
}
