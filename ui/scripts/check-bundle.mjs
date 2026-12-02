import { readdir, readFile } from 'node:fs/promises';
import { gzipSync } from 'node:zlib';
import { join } from 'node:path';
const files = (await readdir('dist', {recursive:true})).filter(f => /\.(css|js|html)$/.test(f));
if (!files.some(f => f.endsWith('.js')) || !files.some(f => f.endsWith('.css'))) throw Error('Missing dashboard assets');
let total = 0;
for (const file of files) total += gzipSync(await readFile(join('dist', file))).length;
console.log(`${total} / 150000 bytes gzipped`);
if (total > 150000) process.exitCode = 1;
