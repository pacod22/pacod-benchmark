import { describe, expect, it } from 'vitest';
import { pdfName } from './print-name.ts';

describe('pdfName', () => {
	it('names a run, a cell and a comparison', () => {
		expect(pdfName('01JABCDEF')).toBe('pacod-bench-01JABCDEF');
		expect(pdfName('01JABCDEF', 'cell', 3)).toBe('pacod-bench-01JABCDEF-cell-3');
		expect(pdfName('compare', 'aaaa1111', 'bbbb2222')).toBe(
			'pacod-bench-compare-aaaa1111-bbbb2222'
		);
	});

	it('keeps only characters every file system accepts', () => {
		expect(pdfName('a/b\\c: d?*')).toBe('pacod-bench-a-b-c-d');
		expect(pdfName('', '  ', 'x')).toBe('pacod-bench-x');
	});
});
