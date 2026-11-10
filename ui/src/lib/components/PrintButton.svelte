<script lang="ts">
	/** Opens the browser's print dialogue for the page, where it is saved as a PDF. */
	import { onMount } from 'svelte';
	import FileDown from '@lucide/svelte/icons/file-down';
	import { printPage, watchPrint } from '#lib/print.ts';

	interface Props {
		/** The name proposed for the PDF, without `.pdf`: see `pdfName`. */
		filename: string;
	}

	let { filename }: Props = $props();

	onMount(watchPrint);
</script>

<button type="button" class="btn no-print" onclick={() => void printPage(filename)}
	><FileDown size={15} /> Download as PDF</button
>
