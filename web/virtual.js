// Pure layout and windowing math for virtualized `#items` rendering across
// `list`, `grid`, and `photos` modes. Shared by browser.js and Node tests.

export function gridLayout({ containerWidth, mode, rootFontPx = 16, measuredRowHeight = 0 }) {
	const width = Math.max(0, Number(containerWidth) || 0);
	const rem = Math.max(8, Number(rootFontPx) || 16);
	if (mode === "list") {
		return {
			cols: 1,
			rowHeight: measuredRowHeight > 0 ? measuredRowHeight : 44,
			gap: 0,
			padTop: 0,
		};
	}
	if (mode === "photos") {
		const gap = 4;
		const pad = 4;
		const minCol = 10 * rem;
		const inner = Math.max(minCol, width - pad * 2);
		const cols = Math.max(1, Math.floor((inner + gap) / (minCol + gap)));
		const cell = (inner - gap * (cols - 1)) / cols;
		return {
			cols,
			rowHeight: measuredRowHeight > 0 ? measuredRowHeight : cell,
			gap,
			padTop: pad,
		};
	}
	const gap = 0.25 * rem;
	const pad = rem;
	const minCol = 7.5 * rem;
	const inner = Math.max(minCol, width - pad * 2);
	const cols = Math.max(1, Math.floor((inner + gap) / (minCol + gap)));
	return {
		cols,
		rowHeight: measuredRowHeight > 0 ? measuredRowHeight : 120,
		gap,
		padTop: pad,
	};
}

// Compute the visible item range `[startIndex, endIndex)` plus exact pixel
// spacer heights so total scroll height matches unvirtualized rendering.
export function virtualWindow({
	total,
	scrollTop = 0,
	viewportHeight = 600,
	cols = 1,
	rowHeight = 44,
	gap = 0,
	padTop = 0,
	overscan = 3,
}) {
	if (total <= 0) {
		return {
			startRow: 0,
			endRow: 0,
			startIndex: 0,
			endIndex: 0,
			totalRows: 0,
			topSpacer: 0,
			bottomSpacer: 0,
		};
	}
	const safeCols = Math.max(1, Math.floor(cols));
	const safeRow = Math.max(1, rowHeight);
	const safeGap = Math.max(0, gap);
	const stride = safeRow + safeGap;
	const totalRows = Math.ceil(total / safeCols);
	const adjScroll = Math.max(0, scrollTop - padTop);
	const firstVisible = Math.floor(adjScroll / stride);
	const visibleRows = Math.ceil(Math.max(viewportHeight, stride) / stride) + 1;
	const startRow = Math.max(0, Math.min(totalRows - 1, firstVisible - overscan));
	const endRow = Math.min(totalRows, firstVisible + visibleRows + overscan);
	const startIndex = startRow * safeCols;
	const endIndex = Math.min(total, endRow * safeCols);
	// Subtract one CSS grid gap when a spacer is present so the grid's row gap
	// between the spacer and the first/last rendered row produces exact alignment.
	const topSpacer = startRow > 0 ? Math.max(0, startRow * stride - safeGap) : 0;
	const remRows = totalRows - endRow;
	const bottomSpacer = remRows > 0 ? Math.max(0, remRows * stride - safeGap) : 0;
	return {
		startRow,
		endRow,
		startIndex,
		endIndex,
		totalRows,
		topSpacer,
		bottomSpacer,
	};
}

// Minimal scrollTop adjustment to bring `index` inside the viewport (nearest edge).
export function scrollTopForIndex({
	index,
	cols = 1,
	rowHeight = 44,
	gap = 0,
	padTop = 0,
	scrollTop = 0,
	viewportHeight = 600,
}) {
	const safeCols = Math.max(1, Math.floor(cols));
	const stride = Math.max(1, rowHeight) + Math.max(0, gap);
	const row = Math.floor(Math.max(0, index) / safeCols);
	const top = padTop + row * stride;
	const bottom = top + Math.max(1, rowHeight);
	if (top < scrollTop) return top;
	if (bottom > scrollTop + viewportHeight) return Math.max(0, bottom - viewportHeight);
	return scrollTop;
}
