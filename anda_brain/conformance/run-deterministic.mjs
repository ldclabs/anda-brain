// Runs the full `interface` (22 vectors) and `reliability` (17 vectors) suites
// against the real `anda_brain` engine adapter through KIP's conformance runner.
//
//   KIP_ROOT=/abs/path/KIP ANDA_BRAIN_BIN=/abs/path/target/release/anda_brain node run-deterministic.mjs
import { readdir, readFile } from 'node:fs/promises'
import path from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import adapter from './adapter.mjs'

const here = path.dirname(fileURLToPath(import.meta.url))
const kip = process.env.KIP_ROOT ?? path.resolve(here, '../../../KIP')
const { runMemoryVectors } = await import(pathToFileURL(path.join(kip, 'conformance/runner.mjs')))

const reports = {}
let allPassed = true
for (const suite of ['interface', 'reliability']) {
  const dir = path.join(kip, 'conformance/vectors', suite)
  const files = (await readdir(dir)).filter((f) => f.endsWith('.json')).sort()
  const vectors = await Promise.all(files.map(async (f) => JSON.parse(await readFile(path.join(dir, f), 'utf8'))))
  const report = await runMemoryVectors(adapter, vectors)
  reports[suite] = {
    overall_status: report.overall_status,
    summary: report.summary,
    capabilities: report.adapter?.capabilities ?? []
  }
  if (report.overall_status !== 'PASS') allPassed = false
}
console.log(JSON.stringify(reports, null, 2))
process.exit(allPassed ? 0 : 1)
