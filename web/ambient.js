// The first screen's weather: a sea of cloud below the words, printed in
// glyphs as a halftone. Noise makes the cloud; it is lit along its tops and
// thins out into dots beneath, and it drifts and billows. All worked out here,
// nothing fetched.

// The marks sit on a lattice turned 45°: this many CSS pixels apart along a
// row, the rows half as far apart, every other one shifted by half.
const STEP = 16;
const MARKS = ["·", ":", "+", "*"]; // faint to bright
const FOLD = 1 / 340; // one billow is about this many pixels across
const PACE = 100; // ms between frames, each of which looks at a quarter of the marks

const fade = (t) => t * t * t * (t * (t * 6 - 15) + 10);
const ramp = (from, to, x) => fade(Math.min(1, Math.max(0, (x - from) / (to - from))));

// Draws on `canvas`, in its CSS colour and font, while it's in view. Returns
// what stops it for good.
export function ambient(canvas) {
	const ctx = canvas.getContext("2d");
	const still = matchMedia("(prefers-reduced-motion: reduce)");
	// a lattice of slopes, new on every visit
	const turns = Float32Array.from({ length: 4096 }, () => Math.random() * 2 * Math.PI);
	const slopeX = turns.map(Math.cos);
	const slopeY = turns.map(Math.sin);
	// smooth noise between about -0.7 and 0.7
	const noise = (x, y) => {
		const xi = Math.floor(x);
		const yi = Math.floor(y);
		const xf = x - xi;
		const yf = y - yi;
		const row = (yi & 63) << 6;
		const next = ((yi + 1) & 63) << 6;
		const left = xi & 63;
		const right = (xi + 1) & 63;
		const a = slopeX[row | left] * xf + slopeY[row | left] * yf;
		const b = slopeX[row | right] * (xf - 1) + slopeY[row | right] * yf;
		const c = slopeX[next | left] * xf + slopeY[next | left] * (yf - 1);
		const d = slopeX[next | right] * (xf - 1) + slopeY[next | right] * (yf - 1);
		const u = fade(xf);
		return a + (b - a) * u + (c - a + (a - b - c + d) * u) * fade(yf);
	};

	let cols = 0;
	let rows = 0;
	let size = STEP; // a mark's box, in the canvas's own pixels
	// the margin in it around the ink: the boxes of neighbouring rows overlap
	// there, so only the middle is ever cleared or drawn
	let pad = 0;
	let sink = new Float32Array(0);
	let light = new Float32Array(0);
	let dust = new Float32Array(0);
	// what each cell shows now, as one number: only those that change are redrawn
	let shown = new Uint8Array(0);
	const atlas = document.createElement("canvas");

	// The lattice for the canvas's size: each mark drawn once, to be stamped;
	// how far under the cloud tops each one lies (they rise to either side of
	// the words, where a window is wide enough); and the fade toward the foot,
	// and at the very top, so no billow ends at the canvas's edge.
	function fit() {
		const { width, height } = canvas.getBoundingClientRect();
		if (!width || !height) return;
		const scale = Math.min(devicePixelRatio, 2);
		canvas.width = Math.round(width * scale);
		canvas.height = Math.round(height * scale);
		// even, so that half a step is whole pixels and a cleared box has clean edges
		size = 2 * Math.round((STEP * scale) / 2);
		pad = Math.floor(size / 5);
		cols = Math.ceil(width / STEP) + 1;
		rows = Math.ceil((2 * height) / STEP) + 1;
		sink = new Float32Array(cols * rows);
		light = new Float32Array(cols * rows);
		dust = Float32Array.from({ length: cols * rows }, Math.random);
		shown = new Uint8Array(cols * rows);
		for (let r = 0, i = 0; r < rows; r++) {
			for (let c = 0; c < cols; c++, i++) {
				const tops = height * (0.41 - 0.28 * ramp(280, 1000, Math.abs((c + (r & 1) / 2) * STEP - width / 2)));
				sink[i] = ((r * STEP) / 2 - tops) / 240;
				light[i] = ramp(0, 0.12, r / rows) * ramp(1, 0.57, r / rows);
			}
		}
		const style = getComputedStyle(canvas);
		atlas.width = MARKS.length * size;
		atlas.height = size;
		const pen = atlas.getContext("2d");
		pen.font = `${(parseFloat(style.fontSize) * size) / STEP}px ${style.fontFamily}`;
		pen.fillStyle = style.color;
		pen.textAlign = "center";
		pen.textBaseline = "middle";
		MARKS.forEach((mark, i) => pen.fillText(mark, (i + 0.5) * size, size / 2));
		draw(performance.now());
	}

	// Works out the cloud at one cell in four (`part`), or at them all, and
	// redraws those whose mark or brightness changed.
	function draw(now, part = -1) {
		const t = now * 0.00001;
		const ink = size - 2 * pad;
		for (let r = 0, i = 0; r < rows; r++) {
			const y = ((r * STEP) / 2) * FOLD * 1.3;
			for (let c = 0; c < cols; c++, i++) {
				// clear sky, or faded out: nothing to work out
				if (sink[i] < -1 || light[i] < 0.02 || (part >= 0 && ((c + 2 * r) & 3) !== part)) continue;
				const x = (c + (r & 1) / 2) * STEP * FOLD - t;
				// the cloud folds over itself as it goes
				const fold = noise(x * 0.6 + 7.1, y * 0.6 + t * 2);
				const cloud = sink[i] + noise(x + fold, y + fold - t) + 0.6 * Math.abs(noise(x * 2 - fold, y * 2 + t * 3)) - 0.15;
				// lit along its top, and dimmer with depth, where it thins out
				const glow = ramp(-0.1, 0.14, cloud) * (0.1 + 0.9 * Math.exp(-2.4 * Math.max(0, cloud)));
				// how bright, in sixtieths, and the heavier the mark the brighter: a
				// cell's dust blurs where one mark ends, and thins the faint ones out
				const bright = dust[i] > glow * 5 ? 0 : Math.round((3 + 36 * glow) * light[i]);
				const mark = Math.max(0, Math.min(MARKS.length - 1, Math.floor(glow * 5.4 + dust[i] - 0.6)));
				const shows = bright < 2 ? 0 : bright * 4 + mark;
				if (shows === shown[i]) continue;
				shown[i] = shows;
				const left = (c + (r & 1) / 2 - 0.5) * size + pad;
				const top = (r / 2 - 0.5) * size + pad;
				ctx.clearRect(left, top, ink, ink);
				if (!shows) continue;
				ctx.globalAlpha = bright / 60;
				ctx.drawImage(atlas, mark * size + pad, pad, ink, ink, left, top, ink, ink);
			}
		}
	}

	// it runs only in view, and not at all for those who asked for less motion
	let frame = 0;
	let last = 0;
	let turn = 0;
	let seen = false;
	function tick(now) {
		frame = requestAnimationFrame(tick);
		if (now - last < PACE) return;
		last = now;
		draw(now, turn++ & 3);
	}
	function pace() {
		cancelAnimationFrame(frame);
		frame = seen && !still.matches ? requestAnimationFrame(tick) : 0;
	}
	const sized = new ResizeObserver(fit);
	const watched = new IntersectionObserver(([entry]) => ((seen = entry.isIntersecting), pace()));
	sized.observe(canvas);
	watched.observe(canvas);
	still.addEventListener("change", pace);

	return () => {
		sized.disconnect();
		watched.disconnect();
		still.removeEventListener("change", pace);
		cancelAnimationFrame(frame);
	};
}
