/**
 * Printing a page of results, which is how it becomes a PDF: the browser's own Save as PDF.
 * The PDF is a rendering of the page for people; the portable report stays the JSON one.
 *
 * The class `printing` on <html> lays the page out at the width of A4 paper while the page is
 * on screen, before the print dialogue opens. The charts are drawn on a canvas, sized by
 * Chart.js to their container: they have to be sized to the paper first, because a resize in
 * `beforeprint` can still read the screen's width.
 */
import { tick } from 'svelte';
import { Chart } from 'chart.js';

const frame = () => new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));

/** Set while `printPage` runs, so that its own print is not handled twice. */
let active = false;

/**
 * Draws every chart without animation and at least twice as many pixels as it shows, so that
 * the PDF holds the final picture and stays sharp. Gives back how to undo it.
 */
function sharpen(): () => void {
	const saved = new Map<Chart, Pick<Chart['options'], 'animation' | 'devicePixelRatio'>>();
	for (const chart of Object.values(Chart.instances)) {
		// The options as the chart was given them, not as resolved: those come back after.
		const given = chart.config.options ?? {};
		saved.set(chart, {
			animation: given.animation,
			devicePixelRatio: given.devicePixelRatio
		});
		chart.stop();
		chart.options.animation = false;
		chart.options.devicePixelRatio = Math.max(2, window.devicePixelRatio || 1);
		chart.resize();
		chart.update('none');
	}
	return () => {
		for (const [chart, s] of saved) {
			// A chart drawn again for the restored theme is a new one; the old one is gone.
			if (!chart.canvas) continue;
			chart.options.animation = s.animation;
			chart.options.devicePixelRatio = s.devicePixelRatio;
			chart.resize();
			chart.update('none');
		}
	};
}

/**
 * Opens the print dialogue for the page, in the light theme, proposing `filename` as the name
 * of the PDF. Everything is put back once the dialogue closes, and not before: some browsers
 * return from `print()` before they take the page, and would take it dark.
 */
export async function printPage(filename: string): Promise<void> {
	if (active) return;
	active = true;
	const root = document.documentElement;
	const theme = root.dataset.theme;
	const title = document.title;

	root.dataset.theme = 'light';
	root.classList.add('printing');
	document.title = filename;
	// The theme's change redraws the charts in its colours (TimeChart watches data-theme).
	await frame();
	await tick();
	await frame();
	const unsharpen = sharpen();
	await frame();
	await frame();

	addEventListener(
		'afterprint',
		() => {
			root.classList.remove('printing');
			if (theme === undefined) delete root.dataset.theme;
			else root.dataset.theme = theme;
			document.title = title;
			unsharpen();
			active = false;
		},
		{ once: true }
	);
	window.print();
}

let undo: (() => void) | null = null;
let watchers = 0;

function before() {
	if (active) return;
	document.documentElement.classList.add('printing');
	undo = sharpen();
}

function after() {
	if (active || !undo) return;
	document.documentElement.classList.remove('printing');
	undo();
	undo = null;
}

/**
 * Lays the page out for paper when it is printed without the button (Ctrl or Cmd+P). The page
 * prints light through the print styles; a chart already drawn dark keeps its colours, since it
 * cannot be drawn again before the browser takes the page. Each print button watches, so that
 * Chart.js loads only with pages of results; the listeners are added once however many watch.
 */
export function watchPrint(): () => void {
	if (watchers++ === 0) {
		addEventListener('beforeprint', before);
		addEventListener('afterprint', after);
	}
	return () => {
		if (--watchers === 0) {
			removeEventListener('beforeprint', before);
			removeEventListener('afterprint', after);
		}
	};
}
