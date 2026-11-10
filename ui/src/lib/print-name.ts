/**
 * The name a page proposes for its PDF. Browsers take it from the document's title, so it is
 * kept to characters every file system accepts. It names what was measured, never who reads it.
 */
export function pdfName(...parts: (string | number)[]): string {
	return ['pacod-bench', ...parts]
		.map((p) =>
			String(p)
				.replace(/[^A-Za-z0-9._-]+/g, '-')
				.replace(/^-+|-+$/g, '')
		)
		.filter((p) => p.length > 0)
		.join('-');
}
