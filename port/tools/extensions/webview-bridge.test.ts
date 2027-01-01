import { expect, test } from 'bun:test';
import { join } from 'node:path';
import { runInNewContext } from 'node:vm';

test('the webview bridge drops mouse activity reports but forwards extension messages with the same name', async () => {
	// Run the inline part of BRIDGE_SCRIPT without the document-start polyfills that follow it.
	const source = await Bun.file(join(import.meta.dir, '../../../native/crates/app/src/webview.rs')).text();
	const script = source.match(/const BRIDGE_SCRIPT: &str = concat!\(\s*r#"([\s\S]*?)"#/);
	if (!script) throw new Error('Missing BRIDGE_SCRIPT');
	const sent: unknown[] = [];
	const native = { postMessage: (text: string) => sent.push(JSON.parse(text)) };
	const port = runInNewContext(`${script[1]}
		const port = {};
		window.postMessage({ channel: 'webview-ready' }, '*', [port]);
		port`, { window: { webkit: { messageHandlers: { vscodeWebviewHost: native } } } });

	const report = { channel: 'did-mouse-move', data: { screenX: 10, screenY: 20 } };
	port.onmessage({ data: report });
	port.onmessage({ data: { channel: 'onmessage', data: { message: report } } });
	expect(sent).toEqual([
		{ channel: 'webview-ready' },
		{ channel: 'onmessage', data: { message: JSON.stringify(report), buffers: [] } },
	]);
});
