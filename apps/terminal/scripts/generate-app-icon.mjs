import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { Resvg } from '@resvg/resvg-js';

export async function beforePack() {
  const svg = await readFile(new URL('../resources/catus.svg', import.meta.url));
  const png = new Resvg(svg, { fitTo: { mode: 'width', value: 1024 } }).render().asPng();
  const outputDir = new URL('../.tmp/', import.meta.url);
  await mkdir(outputDir, { recursive: true });
  await writeFile(new URL('catus.png', outputDir), png);
}
