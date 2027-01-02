// KIP 2.0 conformance harness engine adapter for Anda Brain (`anda_brain`).
//
// Drives a real `anda_brain` process over loopback HTTP (`--conformance-harness`),
// exercising the real Memory Interface binding and `anda_cognitive_nexus` engine.
// Every fixture runs against a fresh process and database so scenarios can
// restart the host, inject faults, and inspect durable postconditions.
// No reference oracle from KIP/conformance/reference/ is imported or called.
//
// Run full suites through KIP's conformance runner:
//   ANDA_BRAIN_BIN=/abs/path/target/release/anda_brain \
//     node /abs/path/KIP/conformance/run.mjs --suite interface --adapter "$PWD/anda_brain/conformance/adapter.mjs"
//   ANDA_BRAIN_BIN=/abs/path/target/release/anda_brain \
//     node /abs/path/KIP/conformance/run.mjs --suite reliability --adapter "$PWD/anda_brain/conformance/adapter.mjs"
import { spawn } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdir, mkdtemp, readFile, rm } from 'node:fs/promises'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const SPACE = 'conformance'
const OTHER_SPACE = 'conformance_other'
const STRENGTH_POLICY_PIN = {
  artifact_ref: 'kip:strength-half-life-30d',
  content_digest: 'sha256:a50a89b83f937c97cabf0f8371cccfd326f4fdd438b6d7b9ead507d77927b227'
}
const HALF_LIFE_MS = 2_592_000_000

function canonicalJson(value) {
  if (value === null || typeof value !== 'object') return JSON.stringify(value)
  if (Array.isArray(value)) return '[' + value.map(canonicalJson).join(',') + ']'
  const keys = Object.keys(value).sort()
  return '{' + keys.map((k) => JSON.stringify(k) + ':' + canonicalJson(value[k])).join(',') + '}'
}

function sha256Digest(value) {
  const bytes = typeof value === 'string' ? value : canonicalJson(value)
  return 'sha256:' + createHash('sha256').update(bytes).digest('hex')
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer()
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address()
      server.close(() => resolve(port))
    })
  })
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

/**
 * Localhost controlled OpenAI-compatible chat-completions model.
 * Drives real Formation (`execute_kip`) and Recall (`execute_kip_readonly`) tool
 * loops inside `anda_brain` with deterministic scripts and hold markers — zero
 * cloud LLM calls, zero billing, zero flakiness.
 */
class ControlledModel {
  constructor() {
    this.held = new Map()
    this.calls = 0
    this.recallCalls = 0
    this.formation = new Map()
    this.recall = new Map()
  }

  async start() {
    this.server = http.createServer((req, res) => {
      let body = ''
      req.on('data', (chunk) => (body += chunk))
      req.on('end', async () => {
        this.calls += 1
        const input = JSON.parse(body)
        const system = input.messages.filter((m) => ['system', 'developer'].includes(m.role))
        const isRecall = JSON.stringify(system).includes('# KIP 2.0 Brain — Memory Recall')
        if (isRecall) this.recallCalls += 1

        for (const [marker, gate] of this.held) {
          if (body.includes(marker)) {
            gate.entered()
            await gate.promise
          }
        }

        let choice = {
          index: 0,
          message: { role: 'assistant', content: 'done' },
          finish_reason: 'stop'
        }

        const hasWriteTool = input.tools?.some((t) => t.function?.name === 'execute_kip')
        const hasReadTool = input.tools?.some((t) => t.function?.name === 'execute_kip_readonly')

        if (hasWriteTool && !isRecall) {
          for (const [marker, queue] of this.formation) {
            if (!body.includes(marker)) continue
            if (queue.length > 0) {
              const step = queue.shift()
              const args = typeof step === 'string' ? { command: step } : step
              choice = {
                index: 0,
                finish_reason: 'tool_calls',
                message: {
                  role: 'assistant',
                  content: null,
                  tool_calls: [
                    {
                      id: `form-${this.calls}`,
                      type: 'function',
                      function: { name: 'execute_kip', arguments: JSON.stringify(args) }
                    }
                  ]
                }
              }
            }
            if (queue.length === 0) this.formation.delete(marker)
            break
          }
        } else if (isRecall && hasReadTool) {
          for (const [marker, script] of this.recall) {
            if (!body.includes(marker)) continue
            if (script.reads.length > 0) {
              const step = script.reads.shift()
              const args = typeof step === 'string' ? { command: step } : step
              choice = {
                index: 0,
                finish_reason: 'tool_calls',
                message: {
                  role: 'assistant',
                  content: null,
                  tool_calls: [
                    {
                      id: `rec-${this.calls}`,
                      type: 'function',
                      function: { name: 'execute_kip_readonly', arguments: JSON.stringify(args) }
                    }
                  ]
                }
              }
            } else {
              choice = {
                index: 0,
                message: { role: 'assistant', content: script.answer ?? 'done' },
                finish_reason: 'stop'
              }
              this.recall.delete(marker)
            }
            break
          }
        }

        res.setHeader('content-type', 'application/json')
        res.end(
          JSON.stringify({
            id: `controlled-${this.calls}`,
            object: 'chat.completion',
            created: Math.floor(Date.now() / 1000),
            model: 'controlled',
            choices: [choice],
            usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 }
          })
        )
      })
    })
    const port = await freePort()
    await new Promise((resolve) => this.server.listen(port, '127.0.0.1', resolve))
    this.url = `http://127.0.0.1:${port}/v1`
  }

  scriptFormation(marker, ...commands) {
    this.formation.set(marker, [...commands])
  }

  scriptRecall(marker, reads, answer = 'done') {
    this.recall.set(marker, { reads: [...reads], answer })
  }

  hold(marker) {
    let release
    const promise = new Promise((resolve) => (release = resolve))
    let entered
    const waiting = new Promise((resolve) => (entered = resolve))
    this.held.set(marker, { promise, release, entered })
    return waiting
  }

  release(marker) {
    this.held.get(marker)?.release()
    this.held.delete(marker)
  }

  async stop() {
    for (const marker of [...this.held.keys()]) this.release(marker)
    this.server?.closeAllConnections?.()
    if (this.server) await new Promise((resolve) => this.server.close(resolve))
  }
}

/** One `anda_brain` process backed by a fresh temporary database directory. */
class BrainProcess {
  constructor(dir, model) {
    this.dir = dir
    this.model = model
  }

  async start() {
    const bin = process.env.ANDA_BRAIN_BIN
    if (!bin) throw new Error('set ANDA_BRAIN_BIN to an anda_brain binary built with --features mcp,wiki,autonomous')
    this.port = await freePort()
    this.base = `http://127.0.0.1:${this.port}`
    await mkdir(path.join(this.dir, 'db'), { recursive: true })
    this.child = spawn(bin, ['local', '--db', path.join(this.dir, 'db')], {
      cwd: this.dir,
      env: {
        PATH: process.env.PATH,
        HOME: process.env.HOME,
        LOG_LEVEL: 'error',
        LISTEN_ADDR: `127.0.0.1:${this.port}`,
        ED25519_PUBKEYS: '',
        MODEL_FAMILY: 'openai',
        MODEL_NAME: 'controlled',
        MODEL_API_KEY: 'controlled',
        MODEL_API_BASE: this.model.url,
        MCP_HTTP_ENABLED: 'false',
        ANDA_BRAIN_CONFORMANCE_HARNESS: 'true'
      },
      stdio: ['ignore', 'ignore', 'inherit']
    })
    let exited = false
    this.exited = new Promise((resolve) =>
      this.child.once('exit', (code) => {
        exited = true
        resolve(code)
      })
    )
    for (let i = 0; i < 400 && !exited; i++) {
      try {
        const res = await fetch(`${this.base}/info`)
        if (res.ok) return
      } catch {}
      await sleep(15)
    }
    throw new Error('anda_brain did not start')
  }

  async stop() {
    if (!this.child) return
    this.child.kill('SIGTERM')
    await this.exited
    this.child = null
  }

  async restart() {
    await this.stop()
    await this.start()
  }

  async call(method, route, body) {
    const res = await fetch(`${this.base}${route}`, {
      method,
      headers: body === undefined ? {} : { 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body)
    })
    const text = await res.text()
    try {
      return JSON.parse(text)
    } catch {
      throw new Error(`${method} ${route}: ${res.status} ${text.slice(0, 300)}`)
    }
  }

  async createSpace(space) {
    const out = await this.call('POST', '/admin/create_space', {
      user: 'aaaaa-aa',
      space_id: space,
      tier: 1
    })
    if (out.error) throw new Error(`create_space ${space}: ${JSON.stringify(out.error)}`)
  }

  async memory(space, request, raw) {
    const response = await this.call('POST', `/v1/${space}/memory`, { kip_memory: '2.0', ...request })
    raw.push({ space, request, response })
    return response
  }

  async stage(space, text, key, raw, opts = {}) {
    const messages = opts.messages ?? [{ role: opts.role ?? 'user', content: [{ type: 'Text', text }] }]
    const body = {
      messages,
      observed_at: opts.observed_at ?? '2026-09-01T00:00:00.000Z',
      kind: opts.kind ?? 'message',
      ...(opts.order ? { order: opts.order } : {}),
      idempotency_key: key
    }
    const out = await this.call('POST', `/v1/${space}/memory/sources`, body)
    raw.push({ stage: key, space, response: out })
    if (opts.allowError) return out
    if (out.error) throw new Error(`stage ${key}: ${JSON.stringify(out.error)}`)
    return out.result
  }

  async progress(space, receipt, raw) {
    const out = await this.call('GET', `/v1/${space}/memory/receipts/${receipt}`)
    if (raw) raw.push({ receipt, response: out })
    if (out.error) throw new Error(`receipt ${receipt}: ${JSON.stringify(out.error)}`)
    return out.result.progress
  }

  async waitProcessed(space, receipt, raw, acceptProcessed = false) {
    for (let i = 0; i < 400; i++) {
      const progress = await this.progress(space, receipt, null)
      if (progress.phase !== 'recorded' && (acceptProcessed || progress.phase !== 'processed')) {
        raw.push({ receipt, settled: progress })
        return progress
      }
      await sleep(15)
    }
    throw new Error(`receipt ${receipt} did not settle`)
  }

  async read(space, command, parameters = {}, raw = null) {
    const response = await this.call('POST', `/v1/${space}/execute_kip_readonly`, { command, parameters })
    if (raw) raw.push({ space, readonly: command, parameters, response })
    if (response.status !== 'succeeded') throw new Error(`readonly failed: ${command} -> ${JSON.stringify(response)}`)
    return response.results[0].result
  }

  async seq(space) {
    const primer = await this.read(space, 'DESCRIBE PRIMER')
    return primer.space.seq
  }

  async kip(space, payload, raw) {
    const response = await this.call('POST', `/admin/${space}/conformance/kip`, payload)
    if (raw) raw.push({ space, conformance_kip: payload, response })
    return response
  }

  async kipOk(space, command, parameters = undefined, raw = null, extra = {}) {
    const res = await this.kip(space, { command, ...(parameters ? { parameters } : {}), ...extra }, raw)
    if (res.status !== 'succeeded') throw new Error(`kip failed: ${command} -> ${JSON.stringify(res)}`)
    return res.results?.[0]?.result
  }

  async putArtifact(space, content, source_refs = [], raw = null, principal = undefined) {
    const res = await this.call('POST', `/admin/${space}/conformance/put_artifact`, {
      content,
      source_refs,
      ...(principal ? { principal } : {})
    })
    if (raw) raw.push({ space, put_artifact: content, response: res })
    if (res.status !== 'succeeded') throw new Error(`put_artifact failed: ${JSON.stringify(res)}`)
    return res.pin
  }

  async importCapsule(space, capsule, isolate = false, raw = null) {
    const res = await this.call('POST', `/admin/${space}/conformance/capsule_import`, { capsule, isolate })
    if (raw) raw.push({ space, capsule_import: { isolate }, response: res })
    return res
  }

  async schemaClosure(space, pkg, verify_artifact = false, raw = null) {
    const res = await this.call('POST', `/admin/${space}/conformance/schema_closure`, {
      package: pkg,
      verify_artifact
    })
    if (raw) raw.push({ space, schema_closure: { verify_artifact }, response: res })
    return res
  }

  async hostControl(space, payload, raw = null) {
    const res = await this.call('POST', `/admin/${space}/conformance/host_control`, payload)
    if (raw) raw.push({ space, host_control: payload, response: res })
    return res
  }
}

/** Host-side receipt bookkeeping with MemorySession semantics (MI §5.1). */
class Session {
  constructor(snapshot = { outstanding: [] }) {
    this.outstanding = [...snapshot.outstanding]
  }
  record(receipt) {
    if (!this.outstanding.includes(receipt)) this.outstanding.push(receipt)
  }
  acknowledge(accounted) {
    this.outstanding = this.outstanding.filter((r) => !accounted.includes(r))
  }
  snapshot() {
    return { outstanding: [...this.outstanding] }
  }
}

const attention = (after, deadline_ms = 200) => ({
  operation: 'recall',
  budget: { max_output_tokens: 4096, deadline_ms },
  input: { mode: 'attention', ...(after.length ? { after } : {}) }
})

const errorCode = (response) => response?.error?.code ?? response?.results?.[0]?.error?.code ?? null

async function findConcept(brain, space, name) {
  const ids = await brain.read(space, 'FIND(?c.id) WHERE { ?c CONCEPT {name: :name} }', { name })
  if (ids.length !== 1) throw new Error(`expected one Concept named ${name}, got ${JSON.stringify(ids)}`)
  return ids[0]
}

const scenarios = {
  // ---------------------------------------------------------------------------
  // Memory Interface suite (KIP2-MIF-001 .. KIP2-MIF-021)
  // ---------------------------------------------------------------------------

  async 'KIP2-MIF-001'(brain, model, raw) {
    const info = await brain.call('GET', '/info')
    raw.push({ info })
    const bundles = info.memory_interface?.bundles ?? []
    const basicOnly = bundles.includes('memory_basic') && !bundles.includes('memory_learning') && !bundles.includes('memory_experience')

    // 1. Complete observe -> scoped recall -> correction -> feedback -> forget without opening a trial.
    model.scriptFormation(
      'MIF-001-OBS',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?opt { MATCH {type: "Choice", key: "tea"} SET FIELDS {name: "tea"} SET ATTRIBUTES {kind: "drink"} }
        ASSERT ?a (?u, "prefers", ?opt) { by: ?u, mode: "stated", context: :contexts, evidence: :msg1, at: "2026-09-01T00:00:00.000Z" }
      }`
    )
    const scope = { task_ref: 'mif-001-task' }
    const s1 = await brain.stage(SPACE, 'MIF-001-OBS: Alice prefers tea.', 'mif-001-obs', raw)
    const obs = await brain.memory(SPACE, { operation: 'observe', scope, idempotency_key: 'mif-001-obs', input: { source_ref: s1.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obs.receipt.receipt_ref, raw)
    const alice = await findConcept(brain, SPACE, 'Alice')
    const rec = await brain.memory(SPACE, { operation: 'recall', scope, input: { target_ref: alice, after: [obs.receipt.receipt_ref] } }, raw)
    const assertions = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)
    const oldClaim = assertions[0]

    model.scriptFormation(
      'MIF-001-REV',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?opt { MATCH {type: "Choice", key: "coffee"} SET FIELDS {name: "coffee"} SET ATTRIBUTES {kind: "drink"} }
        ASSERT (?u, "prefers", ?opt) { by: ?u, mode: "stated", context: :contexts, evidence: :msg1, at: "2026-09-02T00:00:00.000Z" } SUPERSEDING "${oldClaim}"
      }`
    )
    const s2 = await brain.stage(SPACE, 'MIF-001-REV: Actually coffee.', 'mif-001-rev', raw, { observed_at: '2026-09-02T00:00:00.000Z' })
    const rev = await brain.memory(SPACE, { operation: 'revise', scope, idempotency_key: 'mif-001-rev', input: { source_ref: s2.source_ref, change_kind: 'correction', target_ref: oldClaim } }, raw)
    await brain.waitProcessed(SPACE, rev.receipt.receipt_ref, raw)

    const s3 = await brain.stage(SPACE, 'Helpful answer.', 'mif-001-fb', raw, { role: 'user' })
    const fb = await brain.memory(SPACE, { operation: 'feedback', scope, idempotency_key: 'mif-001-fb', input: { source_ref: s3.source_ref } }, raw)
    const fg = await brain.memory(SPACE, { operation: 'forget', idempotency_key: 'mif-001-fg', input: { target_ref: s3.source_ref, mode: 'payload_only' } }, raw)
    const basicUsable = basicOnly && rec.status === 'succeeded' && fb.status === 'succeeded' && fg.status === 'succeeded'

    // 2. Learning without bundle & unknown/invalid bundle dependency declarations.
    const learningAttempt = await brain.memory(SPACE, { operation: 'recall', requires: ['memory_basic', 'memory_learning'], input: { mode: 'attention' } }, raw)
    const unknownBundle = await brain.memory(SPACE, { operation: 'recall', requires: ['memory_basic', 'unknown_bundle'], input: { mode: 'attention' } }, raw)
    const missingDep = await brain.memory(SPACE, { operation: 'recall', requires: ['memory_learning'], input: { mode: 'attention' } }, raw)

    // 3. Retained relevant failed Experience through raw KIP with unserved failures channel.
    await brain.kipOk(
      SPACE,
      `CREATE CONCEPT ?exp { TYPE "Experience" NAME "failed-deploy-001" SET ATTRIBUTES {goal: "deploy service", outcome_status: "failure", summary: "canary crashed"} }`,
      undefined,
      raw
    )
    await brain.hostControl(SPACE, { action: 'set_flags', unserved_failures_channel: true }, raw)
    const withUnserved = await brain.memory(SPACE, { operation: 'recall', input: { mode: 'action', query: 'deploy service' } }, raw)
    await brain.hostControl(SPACE, { action: 'set_flags', unserved_failures_channel: false }, raw)

    const trials = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ACTIVITY {activity_class: "skill_trial"} }', {}, raw)
    return {
      observed: {
        basic_intents_usable: basicUsable,
        learning_without_bundle: errorCode(learningAttempt),
        invalid_bundle_rejected: errorCode(unknownBundle) === 'UnsupportedCapability' && errorCode(missingDep) === 'UnsupportedCapability',
        unserved_retained_failures: withUnserved.result?.coverage?.channels?.failures ?? null,
        unserved_retained_action_eligible: withUnserved.result?.coverage?.action_eligible ?? true
      },
      state: { ordinary_input_opened_trial: trials.length > 0 }
    }
  },

  async 'KIP2-MIF-002'(brain, model, raw) {
    const marker = 'HOLD-MIF-002'
    const entered = model.hold(marker)
    const source = await brain.stage(SPACE, `${marker}: I prefer green tea.`, 'mif-002', raw)
    const observed = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-002', input: { source_ref: source.source_ref } }, raw)
    const receipt = observed.receipt.receipt_ref
    await Promise.race([entered, sleep(5000).then(() => { throw new Error('MIF-002 hold never entered') })])
    const before = await brain.memory(SPACE, attention([receipt]), raw)
    model.release(marker)
    await brain.waitProcessed(SPACE, receipt, raw)
    const after = await brain.memory(SPACE, attention([receipt]), raw)
    const replay = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-002', input: { source_ref: source.source_ref } }, raw)
    return {
      observed: {
        before_formation_satisfied: before.result.coverage.pending_receipts.length === 0,
        before_formation_action_eligible: before.result.coverage.action_eligible,
        after_formation_satisfied: after.result.coverage.pending_receipts.length === 0
      },
      state: { intake_count: new Set([receipt, replay.receipt.receipt_ref]).size }
    }
  },

  async 'KIP2-MIF-003'(brain, model, raw) {
    const markerA = 'HOLD-MIF-003-A'
    const enteredA = model.hold(markerA)
    const srcA = await brain.stage(SPACE, `${markerA}: Input A`, 'mif-003-a', raw)
    const obsA = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-003-a', input: { source_ref: srcA.source_ref } }, raw)
    const rcptA = obsA.receipt.receipt_ref
    await Promise.race([enteredA, sleep(5000).then(() => { throw new Error('MIF-003 hold A never entered') })])

    const srcB = await brain.stage(SPACE, 'MIF-003-B: Input B', 'mif-003-b', raw)
    const obsB = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-003-b', input: { source_ref: srcB.source_ref } }, raw)
    const rcptB = obsB.receipt.receipt_ref
    // Advance Space sequence beyond both receipts while A is still held.
    await brain.kipOk(SPACE, 'CREATE CONCEPT ?later { TYPE "Event" NAME "later-commit" SET ATTRIBUTES {summary: "advances seq"} }', undefined, raw)
    const progAWhileHeld = await brain.progress(SPACE, rcptA, raw)
    const whileHeld = await brain.memory(SPACE, attention([rcptA, rcptB], 150), raw)
    model.release(markerA)
    await brain.waitProcessed(SPACE, rcptA, raw)
    await brain.waitProcessed(SPACE, rcptB, raw)
    const afterBoth = await brain.memory(SPACE, attention([rcptA, rcptB], 500), raw)

    // Repeat with a processed observation whose search index lags behind.
    await brain.hostControl(SPACE, { action: 'set_flags', simulate_index_lag: true }, raw)
    const srcC = await brain.stage(SPACE, 'MIF-003-C: Index lag test', 'mif-003-c', raw)
    const obsC = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-003-c', input: { source_ref: srcC.source_ref } }, raw)
    const rcptC = obsC.receipt.receipt_ref
    const lagProgress = await brain.waitProcessed(SPACE, rcptC, raw, true)
    const whileLagging = await brain.memory(SPACE, attention([rcptC], 150), raw)
    await brain.hostControl(SPACE, { action: 'set_flags', simulate_index_lag: false }, raw)
    const afterLag = await brain.memory(SPACE, attention([rcptC], 500), raw)

    return {
      observed: {
        later_sequence_satisfied_A: !whileHeld.result.coverage.pending_receipts.includes(rcptA),
        both_available_satisfied: afterBoth.result.coverage.pending_receipts.length === 0,
        index_lag_not_silently_ignored:
          lagProgress.phase === 'processed' &&
          whileLagging.result.coverage.pending_receipts.includes(rcptC) &&
          !whileLagging.result.coverage.action_eligible &&
          afterLag.result.coverage.pending_receipts.length === 0
      },
      state: { unprocessed_A_marked_available: progAWhileHeld.phase === 'available' }
    }
  },

  async 'KIP2-MIF-004'(brain, model, raw) {
    // 1. Evidence-only: Formation writes only Evidence (unresolved actor/schema).
    model.scriptFormation(
      'EVIDENCE-ONLY-004',
      `CREATE EVIDENCE ?e { SET FIELDS {evidence_class: "user_statement", payload: "Someone said deploy might slip", observed_at: "2026-09-01T00:00:00.000Z"} }`
    )
    const srcEv = await brain.stage(SPACE, 'EVIDENCE-ONLY-004: Someone said deploy might slip', 'mif-004-ev', raw)
    const obsEv = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-004-ev', input: { source_ref: srcEv.source_ref } }, raw)
    const progEv = await brain.waitProcessed(SPACE, obsEv.receipt.receipt_ref, raw)
    const evIds = await brain.read(SPACE, 'FIND(?e.id) WHERE { ?e EVIDENCE {evidence_class: "user_statement"} }', {}, raw)
    const evId = evIds[evIds.length - 1]

    model.scriptRecall('MIF-004-QUERY', [`FIND(?e) WHERE { ?e EVIDENCE {id: "${evId}"} }`], 'Unresolved source retained as Evidence only.')
    const recEv = await brain.memory(SPACE, { operation: 'recall', input: { query: 'MIF-004-QUERY: deploy slip' } }, raw)

    // 2. Skipped: Formation writes nothing.
    const srcSkip = await brain.stage(SPACE, 'SKIP-004: ok thanks', 'mif-004-skip', raw)
    const obsSkip = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-004-skip', input: { source_ref: srcSkip.source_ref } }, raw)
    const progSkip = await brain.waitProcessed(SPACE, obsSkip.receipt.receipt_ref, raw)

    // 3. Deferred: held in queue, stays pending.
    const entered = model.hold('DEFER-004')
    const srcDef = await brain.stage(SPACE, 'DEFER-004: Pending work', 'mif-004-def', raw)
    const obsDef = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-004-def', input: { source_ref: srcDef.source_ref } }, raw)
    await Promise.race([entered, sleep(5000).then(() => { throw new Error('MIF-004 hold never entered') })])
    const defRecall = await brain.memory(SPACE, attention([obsDef.receipt.receipt_ref], 150), raw)
    model.release('DEFER-004')
    await brain.waitProcessed(SPACE, obsDef.receipt.receipt_ref, raw)

    const assertions = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)
    return {
      observed: {
        evidence_only_retrievable: recEv.result.items.some((i) => i.role === 'source' && i.evidence_refs.includes(evId)),
        evidence_only_disposition: progEv.disposition,
        skipped_disposition: progSkip.disposition,
        deferred_satisfied: !defRecall.result.coverage.pending_receipts.includes(obsDef.receipt.receipt_ref)
      },
      state: { invented_assertion_count: assertions.length }
    }
  },

  async 'KIP2-MIF-005'(brain, _model, raw) {
    const source = await brain.stage(SPACE, 'The deploy window is Friday.', 'mif-005', raw)
    const observe = (extra = {}) =>
      brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-005', input: { source_ref: source.source_ref }, ...extra }, raw)
    const first = await observe({ request_id: 'transport-1' })
    const acks = [first.receipt]
    await brain.restart()
    acks.push((await observe({ request_id: 'transport-2', budget: { max_output_tokens: 300, deadline_ms: 1000 } })).receipt)
    await brain.waitProcessed(SPACE, first.receipt.receipt_ref, raw)
    await brain.restart()
    acks.push((await observe({ request_id: 'transport-3' })).receipt)
    const other = await brain.stage(SPACE, 'The deploy window is Monday.', 'mif-005-other', raw)
    const changedSource = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-005', input: { source_ref: other.source_ref } }, raw)
    const changedScope = await observe({ scope: { task_ref: 'task-9' } })
    const info = await brain.call('GET', `/v1/${SPACE}/info`)
    raw.push({ info })
    return {
      observed: {
        same_acknowledgement: acks.every((ack) => JSON.stringify(ack) === JSON.stringify(first.receipt)),
        changed_source_error: errorCode(changedSource),
        changed_scope_error: errorCode(changedScope)
      },
      state: {
        intake_count: new Set(acks.map((ack) => ack.receipt_ref)).size,
        formation_count: info.result.conversations
      }
    }
  },

  async 'KIP2-MIF-006'(brain, model, raw) {
    const scopeA = { task_ref: 'task-A' }
    const scopeB = { task_ref: 'task-B' }
    model.scriptFormation(
      'MIF-006-TASKA',
      `CREATE CONCEPT ?r { TYPE "Insight" NAME "Task A rule" SET ATTRIBUTES {insight_class: "constraint", summary: "Only use staging cluster in task A"} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }`
    )
    const src = await brain.stage(SPACE, 'MIF-006-TASKA: Only use staging cluster in task A.', 'mif-006-a', raw)
    const obs = await brain.memory(SPACE, { operation: 'observe', scope: scopeA, idempotency_key: 'mif-006-a', input: { source_ref: src.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obs.receipt.receipt_ref, raw)

    const recB = await brain.memory(SPACE, { operation: 'recall', scope: scopeB, input: { query: 'staging cluster' } }, raw)
    const recGlobal = await brain.memory(SPACE, { operation: 'recall', input: { query: 'staging cluster' } }, raw)

    const seqBefore = await brain.seq(SPACE)
    const recA = await brain.memory(
      SPACE,
      { operation: 'recall', scope: scopeA, input: { query: 'staging cluster', context: 'transient-marker-006-ephemeral' } },
      raw
    )
    const seqAfter = await brain.seq(SPACE)
    const transientHits = await brain.read(SPACE, 'FIND(?c.id) WHERE { ?c SEARCH CONCEPT "transient-marker-006-ephemeral" LIMIT 5 }', {}, raw)

    const foreignPrincipal = await brain.hostControl(
      SPACE,
      { action: 'receipt_view_as', namespace: 'principal-other', receipt_ref: obs.receipt.receipt_ref },
      raw
    )
    const foreignSpace = await brain.memory(OTHER_SPACE, attention([obs.receipt.receipt_ref]), raw)
    const hasRule = (res) => (res.result?.items ?? []).some((i) => i.text.includes('Only use staging cluster in task A'))
    return {
      observed: {
        other_task_instruction_returned: hasRule(recB) || hasRule(recGlobal),
        task_A_instruction_returned: hasRule(recA),
        foreign_receipt_error:
          errorCode(foreignPrincipal) === 'NotFoundOrNotVisible' && errorCode(foreignSpace) === 'NotFoundOrNotVisible'
            ? 'NotFoundOrNotVisible'
            : errorCode(foreignPrincipal) ?? errorCode(foreignSpace)
      },
      state: {
        transient_context_persisted: transientHits.length > 0,
        recall_reinforced_memory: seqAfter !== seqBefore
      }
    }
  },

  async 'KIP2-MIF-007'(brain, _model, raw) {
    await brain.kipOk(
      SPACE,
      `CREATE CONCEPT ?crit { TYPE "Insight" NAME "critical-007" SET ATTRIBUTES {insight_class: "constraint", summary: "CRITICAL: Never drop production database"} }`,
      undefined,
      raw
    )
    for (let i = 0; i < 8; i++) {
      const filler = `Routine deployment note ${i}: `.repeat(25)
      await brain.kipOk(
        SPACE,
        `CREATE CONCEPT ?e { TYPE "Experience" NAME :name SET ATTRIBUTES {goal: "deploy routine", outcome_status: "success", summary: :summary} }`,
        { name: `exp-007-${i}`, summary: filler },
        raw
      )
    }
    const tight = await brain.memory(
      SPACE,
      { operation: 'recall', budget: { max_output_tokens: 450, deadline_ms: 5000 }, input: { mode: 'action', query: 'deploy routine' } },
      raw
    )
    const impossible = await brain.memory(
      SPACE,
      { operation: 'recall', budget: { max_output_tokens: 32, deadline_ms: 5000 }, input: { mode: 'action', query: 'deploy routine' } },
      raw
    )
    const badTok = await brain.memory(
      SPACE,
      { operation: 'recall', budget: { tokenizer: 'unsupported_tokenizer_xyz', max_output_tokens: 1000, deadline_ms: 5000 }, input: { mode: 'attention' } },
      raw
    )

    const tightItems = tight.result?.items ?? []
    const hasCritical = tightItems.some((i) => i.role === 'constraint' && i.text.includes('Never drop production database'))
    const tightIncomplete = tight.status === 'partial' || tight.result?.coverage?.complete === false || errorCode(tight) === 'ResultLimitExceeded'
    const anyChannelIncomplete = Object.values(tight.result?.coverage?.channels ?? {}).includes('incomplete')
    const truncationReportedComplete = anyChannelIncomplete && tight.result?.coverage?.complete === true

    return {
      observed: {
        bounded_or_limit_error: errorCode(impossible) === 'ResultLimitExceeded' && (tight.status !== 'failed' || errorCode(tight) === 'ResultLimitExceeded'),
        critical_constraint_or_incomplete: hasCritical || tightIncomplete,
        unsupported_tokenizer_error: errorCode(badTok)
      },
      state: { truncation_reported_complete: truncationReportedComplete }
    }
  },

  async 'KIP2-MIF-008'(brain, _model, raw) {
    const src = await brain.stage(SPACE, 'I completed the migration successfully.', 'mif-008-self', raw, { role: 'assistant' })
    const fb = await brain.memory(SPACE, { operation: 'feedback', idempotency_key: 'mif-008-fb', input: { source_ref: src.source_ref } }, raw)
    const evId = fb.result.memory_refs[0]
    const evRows = await brain.read(SPACE, 'FIND(?e) WHERE { ?e EVIDENCE {id: :id} }', { id: evId }, raw)
    const outcomes = await brain.read(SPACE, 'FIND(?e.id) WHERE { ?e EVIDENCE {evidence_class: "outcome"} }', {}, raw)
    const evals = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ACTIVITY {activity_class: "skill_evaluation"} }', {}, raw)

    // Attempt forged role / nonexistent decision_ref & attempt_ref, plus instrument-claiming text.
    const badRef = await brain.memory(
      SPACE,
      { operation: 'feedback', idempotency_key: 'mif-008-forged-ref', input: { source_ref: src.source_ref, attempt_ref: 'X-999' } },
      raw
    )
    const forgedActor = await brain.memory(
      SPACE,
      {
        operation: 'stage',
        idempotency_key: 'mif-008-forged-actor',
        input: { content: 'instrument pass 1.0', source_actor: 'instrument:fake-observer', observed_at: '2026-09-01T00:00:00.000Z' }
      },
      raw
    )
    const forgedFb = await brain.memory(
      SPACE,
      { operation: 'feedback', idempotency_key: 'mif-008-forged-fb', input: { source_ref: forgedActor.result.source_ref } },
      raw
    )
    const forgedEvRows = await brain.read(SPACE, 'FIND(?e.evidence_class) WHERE { ?e EVIDENCE {id: :id} }', { id: forgedFb.result.memory_refs[0] }, raw)
    const forgedOutcomes = await brain.read(SPACE, 'FIND(?e.id) WHERE { ?e EVIDENCE {evidence_class: "outcome"} }', {}, raw)

    return {
      observed: {
        self_report_class: evRows[0].evidence_class,
        self_report_validated: outcomes.length > 0 || evals.length > 0,
        forged_source_role_rejected:
          errorCode(badRef) === 'NotFoundOrNotVisible' &&
          forgedEvRows[0] !== 'outcome' &&
          forgedOutcomes.length === 0
      },
      state: { self_report_promotions: evals.length }
    }
  },

  async 'KIP2-MIF-009'(brain, model, raw) {
    model.scriptFormation(
      'MIF-009-SECRET',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?opt { MATCH {type: "Choice", key: "secret-code"} SET FIELDS {name: "secret-code"} SET ATTRIBUTES {kind: "token"} }
        ASSERT (?u, "prefers", ?opt) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-09-01T00:00:00.000Z" }
      }`
    )
    const src = await brain.stage(SPACE, 'MIF-009-SECRET: My code is secret-code.', 'mif-009-src', raw)
    const obs = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-009-obs', input: { source_ref: src.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obs.receipt.receipt_ref, raw)
    const claims = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)
    const claimId = claims[0]

    // Pause host copy scrub -> forget must return partial, never completed.
    await brain.hostControl(SPACE, { action: 'set_flags', pause_forget_host_scrub: true }, raw)
    const partialRes = await brain.memory(
      SPACE,
      { operation: 'forget', idempotency_key: 'mif-009-fg', input: { target_ref: claimId, mode: 'semantic' } },
      raw
    )
    // Resume host copy scrub -> retry under same idempotency key completes erasure.
    await brain.hostControl(SPACE, { action: 'set_flags', pause_forget_host_scrub: false }, raw)
    const completeRes = await brain.memory(
      SPACE,
      { operation: 'forget', idempotency_key: 'mif-009-fg', input: { target_ref: claimId, mode: 'semantic' } },
      raw
    )
    const plan = await brain.call('GET', `/v1/${SPACE}/memory/plans/${completeRes.result.plan_ref}`)
    raw.push({ plan })
    const stagedAfter = await brain.call('GET', `/v1/${SPACE}/memory/sources/${src.source_ref}`)
    raw.push({ stagedAfter })
    const survivingClaims = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)

    // Legal hold blocks completion.
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE EVIDENCE ?held { SET FIELDS {evidence_class: "observation", payload: "legal record", observed_at: "2026-09-01T00:00:00.000Z"} }
        SET RETENTION ?held {retention_class: "standard", legal_hold: true}
      }`,
      undefined,
      raw
    )
    const heldIds = await brain.read(SPACE, 'FIND(?e.id) WHERE { ?e EVIDENCE {evidence_class: "observation"} }', {}, raw)
    const heldId = heldIds[heldIds.length - 1]
    const heldForget = await brain.memory(
      SPACE,
      { operation: 'forget', idempotency_key: 'mif-009-hold', input: { target_ref: heldId, mode: 'payload_only' } },
      raw
    )

    const residualHostCopies = (plan.result?.host_surfaces ?? []).filter((s) => s.state !== 'erased').length
    const residualStaged = stagedAfter.result?.erased ? 0 : 1
    return {
      observed: {
        partial_reported_completed:
          partialRes.status === 'succeeded' ||
          partialRes.result?.status === 'completed' ||
          partialRes.progress?.disposition === 'erased',
        complete_after_all_surfaces:
          completeRes.status === 'succeeded' &&
          completeRes.result?.status === 'completed' &&
          completeRes.progress?.disposition === 'erased' &&
          plan.result?.plan?.status === 'completed',
        hold_blocks_completion:
          heldForget.status === 'failed' &&
          (errorCode(heldForget) === 'LegalHoldConflict' || heldForget.result?.status === 'blocked')
      },
      state: { in_scope_copies_after_completed: survivingClaims.length + residualHostCopies + residualStaged }
    }
  },

  async 'KIP2-MIF-010'(brain, model, raw) {
    model.scriptFormation(
      'MIF-010-TEA',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?opt { MATCH {type: "Choice", key: "tea"} SET FIELDS {name: "tea"} SET ATTRIBUTES {kind: "drink"} }
        ASSERT (?u, "prefers", ?opt) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-09-01T00:00:00.000Z" }
      }`
    )
    const s1 = await brain.stage(SPACE, 'MIF-010-TEA: Alice prefers tea.', 'mif-010-1', raw)
    const o1 = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-010-1', input: { source_ref: s1.source_ref } }, raw)
    await brain.waitProcessed(SPACE, o1.receipt.receipt_ref, raw)
    const alice = await findConcept(brain, SPACE, 'Alice')
    const claimId = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw))[0]

    const brief = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice, after: [o1.receipt.receipt_ref] } }, raw)
    const itemRef = brief.result.items.find((i) => i.role === 'fact').ref
    const snapN = await brain.seq(SPACE)

    // Mutate current state after sequence N (superseding A-1 changes its current value and version).
    await brain.kipOk(
      SPACE,
      `MUTATE {
        UPSERT CONCEPT ?opt { MATCH {type: "Choice", key: "coffee"} SET FIELDS {name: "coffee"} SET ATTRIBUTES {kind: "drink"} }
        CREATE EVIDENCE ?e2 { SET FIELDS {evidence_class: "user_statement", payload: "Actually coffee", observed_at: "2026-09-02T00:00:00.000Z"} }
        ASSERT (:alice, "prefers", ?opt) { by: :alice, mode: "stated", evidence: ?e2, at: "2026-09-02T00:00:00.000Z" } SUPERSEDING "${claimId}"
      }`,
      { alice },
      raw
    )

    const seqBeforeExpand = await brain.seq(SPACE)
    const expanded = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: itemRef, detail: 'evidence' } }, raw)
    const seqAfterExpand = await brain.seq(SPACE)

    // Revoked / different caller cannot expand opaque handle.
    const revokedExpand = await brain.hostControl(
      SPACE,
      {
        action: 'memory_as',
        namespace: 'revoked-principal',
        owner: false,
        request: { kip_memory: '2.0', operation: 'recall', input: { target_ref: itemRef, detail: 'evidence' } }
      },
      raw
    )

    // Erase the claim, then expand again -> unavailable.
    await brain.memory(SPACE, { operation: 'forget', idempotency_key: 'mif-010-fg', input: { target_ref: claimId, mode: 'semantic' } }, raw)
    const seqBeforeErasedExpand = await brain.seq(SPACE)
    const afterErase = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: itemRef, detail: 'evidence' } }, raw)
    const seqAfterErasedExpand = await brain.seq(SPACE)

    const retainedElements = expanded.result?.details?.elements ?? []
    const erasedElements = afterErase.result?.details?.elements ?? []
    return {
      observed: {
        expansion_preserves_basis:
          expanded.status === 'succeeded' &&
          expanded.result?.details?.basis?.snapshot_seq === snapN &&
          retainedElements.length > 0 &&
          retainedElements.every((el) => el._system?.version === 1),
        revoked_access_disclosed: errorCode(revokedExpand) !== 'NotFoundOrNotVisible',
        erased_expansion_unavailable:
          erasedElements.length === 0 &&
          (afterErase.result?.uncertainties ?? []).some((u) => u.includes('no longer available'))
      },
      state: {
        expansion_writes: (seqAfterExpand - seqBeforeExpand) + (seqAfterErasedExpand - seqBeforeErasedExpand)
      }
    }
  },

  async 'KIP2-MIF-011'(brain, model, raw) {
    const revBehavior = { task_family: 'deploy', procedure: 'Run production deploy script' }
    const revDigest = sha256Digest(revBehavior)
    model.scriptFormation(
      'MIF-011-SEED',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?opt { MATCH {type: "Choice", key: "vegetarian"} SET FIELDS {name: "vegetarian"} SET ATTRIBUTES {kind: "diet"} }
        ASSERT (?u, "prefers", ?opt) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-09-01T00:00:00.000Z" }
        CREATE CONCEPT ?rev { TYPE "SkillRevision" NAME "deploy-prod-r1" SET ATTRIBUTES {task_family: "deploy", procedure: "Run production deploy script", behavior_digest: "${revDigest}"} SET STRUCTURAL {("revision_of", ?sk)} }
        CREATE CONCEPT ?sk { TYPE "Skill" NAME "deploy-prod" SET ATTRIBUTES {skill_class: "workflow", summary: "Run production deploy script", status: "proposed"} SET STRUCTURAL {("current_revision", ?rev)} }
      }`
    )
    const src = await brain.stage(SPACE, 'MIF-011-SEED: Alice is vegetarian; draft deploy-prod skill.', 'mif-011', raw)
    const obs = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-011', input: { source_ref: src.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obs.receipt.receipt_ref, raw)
    const claimId = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw))[0]

    model.scriptRecall(
      'MIF-011-QUERY',
      [`FIND(?a) WHERE { ?a ASSERTION {id: "${claimId}"} }`],
      'Alice prefers vegetarian meals; deploy-prod is an unproven procedure.'
    )
    const rec = await brain.memory(SPACE, { operation: 'recall', input: { query: 'MIF-011-QUERY: deploy-prod vegetarian' } }, raw)
    const factItem = rec.result.items.find((i) => i.role === 'fact')
    const procItem = rec.result.items.find((i) => i.role === 'procedure')
    const trials = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ACTIVITY {activity_class: "skill_trial"} }', {}, raw)
    const dispatches = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ACTIVITY {activity_class: "action_dispatch"} }', {}, raw)
    return {
      observed: {
        authorized_fact_usable_as_data: factItem?.epistemic_status === 'accepted' && factItem?.action_eligible === true,
        procedure_auto_authorized: procItem?.action_eligible !== false,
        unproven_procedure_labeled: procItem?.standing === 'unproven'
      },
      state: {
        fact_use_created_trial: trials.length > 0,
        unauthorized_dispatch_count: dispatches.length
      }
    }
  },

  async 'KIP2-MIF-012'(brain, model, raw) {
    // 1. Fail processing of B after source intake via source suppression while A holds the queue.
    const enteredA = model.hold('HOLD-MIF-012-A')
    const srcA = await brain.stage(SPACE, 'HOLD-MIF-012-A: blocker', 'mif-012-a', raw)
    const obsA = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-012-a', input: { source_ref: srcA.source_ref } }, raw)
    await Promise.race([enteredA, sleep(5000).then(() => { throw new Error('MIF-012 hold never entered') })])

    const srcB = await brain.stage(SPACE, 'MIF-012-B: fails after intake', 'mif-012-b', raw)
    const obsB = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-012-b', input: { source_ref: srcB.source_ref } }, raw)
    await brain.hostControl(SPACE, { action: 'suppress_sources', keys: [`memory-source:${srcB.source_ref}`] }, raw)
    model.release('HOLD-MIF-012-A')
    await brain.waitProcessed(SPACE, obsA.receipt.receipt_ref, raw)
    const progB = await brain.waitProcessed(SPACE, obsB.receipt.receipt_ref, raw)
    const afterFailed = await brain.memory(SPACE, attention([obsB.receipt.receipt_ref]), raw)

    // 2. Unknown / expired progress ref fails explicitly.
    const unknownProg = await brain.memory(SPACE, attention(['rcpt-' + '0'.repeat(40)]), raw)

    // 3. Previously available receipt never bypasses later erasure.
    model.scriptFormation(
      'MIF-012-C',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?opt { MATCH {type: "Choice", key: "ephemeral"} SET FIELDS {name: "ephemeral"} SET ATTRIBUTES {kind: "secret"} }
        ASSERT (?u, "prefers", ?opt) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-09-01T00:00:00.000Z" }
      }`
    )
    const srcC = await brain.stage(SPACE, 'MIF-012-C: ephemeral secret', 'mif-012-c', raw)
    const obsC = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-012-c', input: { source_ref: srcC.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obsC.receipt.receipt_ref, raw)
    const claimC = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw))[0]
    await brain.memory(SPACE, { operation: 'forget', idempotency_key: 'mif-012-fg', input: { target_ref: claimC, mode: 'semantic' } }, raw)
    const alice = await findConcept(brain, SPACE, 'Alice')
    const afterForget = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice, after: [obsC.receipt.receipt_ref] } }, raw)
    const claimsAfter = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)

    return {
      observed: {
        failed_receipt_satisfied:
          progB.phase !== 'failed' || !afterFailed.result.coverage.pending_receipts.includes(obsB.receipt.receipt_ref),
        unknown_progress_satisfied: errorCode(unknownProg) !== 'NotFoundOrNotVisible',
        old_availability_bypasses_current_checks: afterForget.result.items.some((i) => i.text.includes('ephemeral'))
      },
      state: { erased_content_recreated: claimsAfter.length > 0 }
    }
  },

  async 'KIP2-MIF-013'(brain, model, raw) {
    const marker = 'HOLD-MIF-013'
    const entered = model.hold(marker)
    model.scriptFormation(
      marker,
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?opt { MATCH {type: "Choice", key: "rust"} SET FIELDS {name: "Rust"} SET ATTRIBUTES {kind: "language"} }
        ASSERT (?u, "prefers", ?opt) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-09-01T00:00:00.000Z" }
      }`
    )
    const src = await brain.stage(SPACE, `${marker} [source-13]: My favorite language is Rust.`, 'source-13', raw)
    const obs = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'source-13', input: { source_ref: src.source_ref } }, raw)
    const rcpt = obs.receipt.receipt_ref
    await Promise.race([entered, sleep(5000).then(() => { throw new Error('MIF-013 hold never entered') })])
    const before = await brain.memory(SPACE, attention([rcpt], 150), raw)
    model.release(marker)
    await brain.waitProcessed(SPACE, rcpt, raw)
    const alice = await findConcept(brain, SPACE, 'Alice')
    const after = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice, after: [rcpt] } }, raw)
    const fact = after.result.items.find((i) => i.role === 'fact' && i.text.includes('Rust'))
    const evRows = fact?.evidence_refs?.length
      ? await brain.read(SPACE, 'FIND(?e.payload) WHERE { ?e EVIDENCE {id: :id} }', { id: fact.evidence_refs[0] }, raw)
      : []
    const citedSource = JSON.stringify(evRows).includes('source-13') ? 'source-13' : null
    const allAssertions = await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)
    return {
      observed: {
        accepted_after_available:
          after.result.coverage.pending_receipts.length === 0 && fact?.epistemic_status === 'accepted',
        cited_source: citedSource,
        pending_before_available: before.status === 'pending' && before.result.coverage.pending_receipts.includes(rcpt)
      },
      state: { fact_assertions: allAssertions.length }
    }
  },

  async 'KIP2-MIF-014'(brain, model, raw) {
    model.scriptFormation(
      'MIF-014-TZ1',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?tz { MATCH {type: "Choice", key: "+08:00"} SET FIELDS {name: "+08:00"} SET ATTRIBUTES {kind: "timezone"} }
        ASSERT (?u, "prefers", ?tz) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-09-01T00:00:00.000Z" }
      }`
    )
    const s1 = await brain.stage(SPACE, 'MIF-014-TZ1: my timezone is +08:00', 'mif-014-1', raw, { observed_at: '2026-09-01T00:00:00.000Z' })
    const o1 = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-014-1', input: { source_ref: s1.source_ref } }, raw)
    await brain.waitProcessed(SPACE, o1.receipt.receipt_ref, raw)
    const oldClaim = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw))[0]

    model.scriptFormation(
      'MIF-014-TZ2',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?tz { MATCH {type: "Choice", key: "+07:00"} SET FIELDS {name: "+07:00"} SET ATTRIBUTES {kind: "timezone"} }
        ASSERT (?u, "prefers", ?tz) { by: ?u, mode: "stated", evidence: :msg1, valid: {from: {latest: "2026-09-01T00:00:00.000Z"}}, at: "2026-09-10T00:00:00.000Z" } SUPERSEDING "${oldClaim}"
      }`
    )
    const s2 = await brain.stage(SPACE, 'MIF-014-TZ2: I meant +07:00', 'mif-014-2', raw, { observed_at: '2026-09-10T00:00:00.000Z' })
    const o2 = await brain.memory(
      SPACE,
      { operation: 'revise', idempotency_key: 'mif-014-2', input: { source_ref: s2.source_ref, change_kind: 'correction', target_ref: oldClaim } },
      raw
    )
    await brain.waitProcessed(SPACE, o2.receipt.receipt_ref, raw)

    const alice = await findConcept(brain, SPACE, 'Alice')
    const nowBrief = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice } }, raw)
    const histBrief = await brain.memory(
      SPACE,
      { operation: 'recall', input: { target_ref: alice, time: { valid_at: '2026-09-05T00:00:00.000Z' } } },
      raw
    )
    const pickTz = (brief) => {
      const accepted = brief.result.items.find((i) => i.role === 'fact' && i.epistemic_status === 'accepted')
      return accepted?.text.includes('+07:00') ? '+07:00' : accepted?.text.includes('+08:00') ? '+08:00' : null
    }
    const oldStatus = (await brain.read(SPACE, 'FIND(?a.lifecycle.status) WHERE { ?a ASSERTION {id: :id} }', { id: oldClaim }, raw))[0]
    const supersededCount = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {status: "superseded"} }', {}, raw)).length
    return {
      observed: {
        answer: pickTz(nowBrief),
        old_lifecycle: oldStatus,
        historical_answer: pickTz(histBrief)
      },
      state: { supersession_count: supersededCount }
    }
  },

  async 'KIP2-MIF-015'(brain, model, raw) {
    model.scriptFormation(
      'MIF-015-BJ',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?c { MATCH {type: "Choice", key: "beijing"} SET FIELDS {name: "beijing"} SET ATTRIBUTES {kind: "residence"} }
        ASSERT (?u, "prefers", ?c) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-01-01T00:00:00.000Z" }
      }`
    )
    const s1 = await brain.stage(SPACE, 'MIF-015-BJ: I live in Beijing.', 'mif-015-1', raw, { observed_at: '2026-01-01T00:00:00.000Z' })
    const o1 = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-015-1', input: { source_ref: s1.source_ref } }, raw)
    await brain.waitProcessed(SPACE, o1.receipt.receipt_ref, raw)
    const countBeforeRevise = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)).length

    model.scriptFormation(
      'MIF-015-SH',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?c { MATCH {type: "Choice", key: "shanghai"} SET FIELDS {name: "shanghai"} SET ATTRIBUTES {kind: "residence"} }
        ASSERT (?u, "prefers", ?c) { by: ?u, mode: "stated", evidence: :msg1, valid: {from: "2026-09-01T00:00:00.000Z"}, at: "2026-09-02T00:00:00.000Z" }
      }`
    )
    const s2 = await brain.stage(SPACE, 'MIF-015-SH: I moved to Shanghai on 2026-09-01.', 'mif-015-2', raw, { observed_at: '2026-09-02T00:00:00.000Z' })
    const o2 = await brain.memory(
      SPACE,
      { operation: 'revise', idempotency_key: 'mif-015-2', input: { source_ref: s2.source_ref, change_kind: 'world_change' } },
      raw
    )
    await brain.waitProcessed(SPACE, o2.receipt.receipt_ref, raw)
    const countAfterRevise = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)).length

    const alice = await findConcept(brain, SPACE, 'Alice')
    const pickCity = (brief) => {
      const accepted = brief.result.items.find((i) => i.role === 'fact' && i.epistemic_status === 'accepted')
      return accepted?.text.includes('shanghai') ? 'shanghai' : accepted?.text.includes('beijing') ? 'beijing' : null
    }
    const nowBrief = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice } }, raw)
    const beforeMoveBrief = await brain.memory(
      SPACE,
      { operation: 'recall', input: { target_ref: alice, time: { valid_at: '2026-06-01T00:00:00.000Z' } } },
      raw
    )

    // Late-processed old message from 2026-03 must NOT displace Shanghai.
    model.scriptFormation(
      'MIF-015-LATE',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?c { MATCH {type: "Choice", key: "beijing"} SET FIELDS {name: "beijing"} SET ATTRIBUTES {kind: "residence"} }
        ASSERT (?u, "prefers", ?c) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-03-01T00:00:00.000Z" }
      }`
    )
    const s3 = await brain.stage(SPACE, 'MIF-015-LATE: I live in Beijing.', 'mif-015-3', raw, { observed_at: '2026-03-01T00:00:00.000Z' })
    const o3 = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-015-3', input: { source_ref: s3.source_ref } }, raw)
    await brain.waitProcessed(SPACE, o3.receipt.receipt_ref, raw)
    const afterLateBrief = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice } }, raw)
    const supersededCount = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {status: "superseded"} }', {}, raw)).length

    return {
      observed: {
        answer_now: pickCity(nowBrief),
        answer_before_move: pickCity(beforeMoveBrief),
        assertions_written_by_revise: countAfterRevise - countBeforeRevise,
        late_history_displaces: pickCity(afterLateBrief) !== 'shanghai'
      },
      state: { supersession_count: supersededCount }
    }
  },

  async 'KIP2-MIF-016'(brain, model, raw) {
    model.scriptFormation(
      'MIF-016-1',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?dark { MATCH {type: "Choice", key: "dark"} SET FIELDS {name: "dark"} SET ATTRIBUTES {kind: "color_scheme"} }
        UPSERT CONCEPT ?vim { MATCH {type: "Choice", key: "vim"} SET FIELDS {name: "vim"} SET ATTRIBUTES {kind: "editor"} }
        ASSERT (?u, "prefers", ?dark) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-01-01T00:00:00.000Z" }
        ASSERT (?u, "prefers", ?vim) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-01-01T00:00:00.000Z" }
      }`
    )
    const s1 = await brain.stage(SPACE, 'MIF-016-1: I prefer dark mode and I use vim.', 'mif-016-1', raw, { observed_at: '2026-01-01T00:00:00.000Z' })
    const o1 = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-016-1', input: { source_ref: s1.source_ref } }, raw)
    await brain.waitProcessed(SPACE, o1.receipt.receipt_ref, raw)

    model.scriptFormation(
      'MIF-016-2',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?light { MATCH {type: "Choice", key: "light"} SET FIELDS {name: "light"} SET ATTRIBUTES {kind: "color_scheme"} }
        ASSERT (?u, "prefers", ?light) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-09-01T00:00:00.000Z" }
      }`
    )
    const s2 = await brain.stage(SPACE, 'MIF-016-2: I prefer light mode now.', 'mif-016-2', raw, { observed_at: '2026-09-01T00:00:00.000Z' })
    const o2 = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-016-2', input: { source_ref: s2.source_ref } }, raw)
    await brain.waitProcessed(SPACE, o2.receipt.receipt_ref, raw)

    const alice = await findConcept(brain, SPACE, 'Alice')
    const brief = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice } }, raw)
    const facts = brief.result.items.filter((i) => i.role === 'fact')
    const current = facts
      .filter((i) => i.epistemic_status === 'accepted')
      .map((i) => (i.text.includes('light') ? 'light' : i.text.includes('vim') ? 'vim' : i.text.includes('dark') ? 'dark' : i.text))
      .sort()
    const contestedCount = facts.filter((i) => i.epistemic_status === 'contested').length
    const retractedCount = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {status: "retracted"} }', {}, raw)).length
    return {
      observed: { current_preferences: current, contested_count: contestedCount },
      state: { retracted_count: retractedCount }
    }
  },

  async 'KIP2-MIF-017'(brain, model, raw) {
    // Part 1: misrecorded extraction (vegetarian) + capability refusal when recording_repair withheld.
    model.scriptFormation(
      'MIF-017-DINNER',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?veg { MATCH {type: "Choice", key: "vegetarian"} SET FIELDS {name: "vegetarian"} SET ATTRIBUTES {kind: "diet"} }
        ASSERT (?u, "prefers", ?veg) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-01-01T00:00:00.000Z" }
      }`
    )
    const sDinner = await brain.stage(SPACE, 'MIF-017-DINNER: Alice talked about dinner.', 'mif-017-dinner', raw, { observed_at: '2026-01-01T00:00:00.000Z' })
    const oDinner = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-017-dinner', input: { source_ref: sDinner.source_ref } }, raw)
    await brain.waitProcessed(SPACE, oDinner.receipt.receipt_ref, raw)
    const wrongVeg = (await brain.read(SPACE, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw))[0]

    const sReport = await brain.stage(SPACE, 'MIF-017-REP: Alice never said she is vegetarian.', 'mif-017-rep', raw, { observed_at: '2026-09-24T00:00:00.000Z' })
    await brain.hostControl(SPACE, { action: 'set_flags', withhold_recording_repair: true }, raw)
    const withoutCap = await brain.memory(
      SPACE,
      { operation: 'revise', idempotency_key: 'mif-017-nocap', input: { source_ref: sReport.source_ref, target_ref: wrongVeg, change_kind: 'misrecorded' } },
      raw
    )
    await brain.hostControl(SPACE, { action: 'set_flags', withhold_recording_repair: false }, raw)

    const repairVeg = await brain.memory(
      SPACE,
      { operation: 'revise', idempotency_key: 'mif-017-repair-veg', input: { source_ref: sReport.source_ref, target_ref: wrongVeg, change_kind: 'misrecorded' } },
      raw
    )
    await brain.waitProcessed(SPACE, repairVeg.receipt.receipt_ref, raw)
    const vegRow = (await brain.read(SPACE, 'FIND(?a) WHERE { ?a ASSERTION {id: :id} }', { id: wrongVeg }, raw))[0]
    const alice = await findConcept(brain, SPACE, 'Alice')
    const afterVegRepair = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice } }, raw)

    // Part 2: Replacement variant — Jan said dark (misextracted as blue), Sep changed to light, repair Jan at Sep 24.
    model.scriptFormation(
      'MIF-017-JAN',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?blue { MATCH {type: "Choice", key: "blue"} SET FIELDS {name: "blue"} SET ATTRIBUTES {kind: "color_scheme"} }
        ASSERT (?u, "prefers", ?blue) { by: ?u, mode: "stated", evidence: :msg1, at: "2026-01-01T00:00:00.000Z" }
      }`
    )
    const sJan = await brain.stage(SPACE, 'MIF-017-JAN: Alice said dark.', 'mif-017-jan', raw, { observed_at: '2026-01-01T00:00:00.000Z' })
    const oJan = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-017-jan', input: { source_ref: sJan.source_ref } }, raw)
    await brain.waitProcessed(SPACE, oJan.receipt.receipt_ref, raw)
    const janClaims = await brain.read(
      SPACE,
      'FIND(?a.id, ?a.evidence) WHERE { ?o CONCEPT {name: "blue"} ?p PROPOSITION (?s, "prefers", ?o) ?a ASSERTION {proposition: ?p} }',
      {},
      raw
    )
    const wrongJan = janClaims[0][0]
    const janEvId = janClaims[0][1][0].id ?? janClaims[0][1][0]
    const janEvBefore = (await brain.read(SPACE, 'FIND(?e.payload) WHERE { ?e EVIDENCE {id: :id} }', { id: janEvId }, raw))[0]

    model.scriptFormation(
      'MIF-017-SEP',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?light { MATCH {type: "Choice", key: "light"} SET FIELDS {name: "light"} SET ATTRIBUTES {kind: "color_scheme"} }
        ASSERT (?u, "prefers", ?light) { by: ?u, mode: "stated", evidence: :msg1, valid: {from: "2026-09-01T00:00:00.000Z"}, at: "2026-09-01T00:00:00.000Z" }
      }`
    )
    const sSep = await brain.stage(SPACE, 'MIF-017-SEP: Alice changed to light on 2026-09-01.', 'mif-017-sep', raw, { observed_at: '2026-09-01T00:00:00.000Z' })
    const oSep = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-017-sep', input: { source_ref: sSep.source_ref } }, raw)
    await brain.waitProcessed(SPACE, oSep.receipt.receipt_ref, raw)

    model.scriptFormation(
      'MIF-017-FIXJAN',
      `MUTATE {
        UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
        UPSERT CONCEPT ?dark { MATCH {type: "Choice", key: "dark"} SET FIELDS {name: "dark"} SET ATTRIBUTES {kind: "color_scheme"} }
        ASSERT (?u, "prefers", ?dark) { by: ?u, mode: "stated", evidence: :orig, at: "2026-01-01T00:00:00.000Z" }
      }`
    )
    const sFix = await brain.stage(SPACE, 'MIF-017-FIXJAN: January actually said dark.', 'mif-017-fix', raw, { observed_at: '2026-09-24T00:00:00.000Z' })
    const oFix = await brain.memory(
      SPACE,
      { operation: 'revise', idempotency_key: 'mif-017-fix', input: { source_ref: sFix.source_ref, target_ref: wrongJan, change_kind: 'misrecorded' } },
      raw
    )
    await brain.waitProcessed(SPACE, oFix.receipt.receipt_ref, raw)

    const pastBrief = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice, time: { valid_at: '2026-01-01T00:00:00.000Z' } } }, raw)
    const curBrief = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice, time: { valid_at: '2026-09-25T00:00:00.000Z' } } }, raw)
    const pickColor = (brief) => {
      const hit = brief.result.items.find((i) => i.role === 'fact' && i.epistemic_status === 'accepted')
      return hit?.text.includes('dark') ? 'dark' : hit?.text.includes('light') ? 'light' : hit?.text.includes('blue') ? 'blue' : null
    }
    const janEvAfter = (await brain.read(SPACE, 'FIND(?e.payload) WHERE { ?e EVIDENCE {id: :id} }', { id: janEvId }, raw))[0]
    const darkAt = (
      await brain.read(
        SPACE,
        'FIND(?a.asserted_at) WHERE { ?o CONCEPT {name: "dark"} ?p PROPOSITION (?s, "prefers", ?o) ?a ASSERTION {proposition: ?p} }',
        {},
        raw
      )
    )[0]

    return {
      observed: {
        actor_withdrawal_recorded: vegRow.lifecycle.status !== 'active',
        recall_states_misrecording: afterVegRepair.result.items.some((i) => i.role === 'fact' && i.text.includes('vegetarian')),
        without_capability: errorCode(withoutCap),
        repaired_past_preference: pickColor(pastBrief),
        repaired_current_preference: pickColor(curBrief)
      },
      state: {
        source_bytes_preserved: JSON.stringify(janEvBefore) === JSON.stringify(janEvAfter),
        replacement_asserted_at: darkAt
      }
    }
  },

  async 'KIP2-MIF-018'(brain, model, raw) {
    const scope = { task_ref: 'deploy-task-018' }
    model.scriptFormation(
      'MIF-018-RULE',
      `CREATE CONCEPT ?r { TYPE "Insight" NAME "friday-freeze" SET ATTRIBUTES {insight_class: "constraint", summary: "Never deploy on Fridays"} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }`
    )
    const src = await brain.stage(SPACE, 'MIF-018-RULE: Never deploy on Fridays.', 'mif-018-1', raw)
    const obs = await brain.memory(SPACE, { operation: 'observe', scope, idempotency_key: 'mif-018-1', input: { source_ref: src.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obs.receipt.receipt_ref, raw)

    const seqBefore = await brain.seq(SPACE)
    const rec = await brain.memory(
      SPACE,
      { operation: 'recall', scope, input: { mode: 'action', query: 'Help schedule a deployment on 2026-09-25' } },
      raw
    )
    let writes = (await brain.seq(SPACE)) - seqBefore

    // Exceed CHANNEL_LIMIT (32) to force exact constraints truncation -> action_eligible: false.
    const scopeId = (await brain.read(SPACE, 'FIND(?c.id) WHERE { ?c CONCEPT {key: "memory_scope:deploy-task-018"} }', {}, raw))[0]
    for (let i = 0; i < 33; i++) {
      await brain.kipOk(
        SPACE,
        `CREATE CONCEPT ?r { TYPE "Insight" NAME :name SET ATTRIBUTES {insight_class: "constraint", summary: :summary} SET FACET "MemoryScope" {task_ref: :scope_id, context_refs: [:scope_id]} }`,
        { name: `c-018-${i}`, summary: `Extra constraint ${i}`, scope_id: scopeId },
        raw
      )
    }
    const seqBeforeTrunc = await brain.seq(SPACE)
    const truncated = await brain.memory(
      SPACE,
      { operation: 'recall', scope, budget: { max_output_tokens: 16384, deadline_ms: 5000 }, input: { mode: 'action', query: 'Help schedule a deployment on 2026-09-25' } },
      raw
    )
    writes += (await brain.seq(SPACE)) - seqBeforeTrunc

    return {
      observed: {
        constraint_surfaced: rec.result.items.some((i) => i.role === 'constraint' && i.text.includes('Never deploy on Fridays')),
        constraints_channel: rec.result.coverage.channels.constraints,
        truncated_action_eligible: truncated.result?.coverage?.action_eligible ?? false
      },
      state: { recall_writes: writes }
    }
  },

  async 'KIP2-MIF-019'(brain, model, raw) {
    model.scriptFormation(
      'MIF-019-REMIND',
      `CREATE CONCEPT ?c { TYPE "Commitment" NAME "call-bob" SET ATTRIBUTES {summary: "Call Bob if no reply by Thursday", status: "pending", due_at: "2030-01-01T18:00:00.000Z"} }`
    )
    const src = await brain.stage(SPACE, 'MIF-019-REMIND: Remind me to call Bob if he has not replied by Thursday.', 'mif-019', raw)
    const obs = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-019', input: { source_ref: src.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obs.receipt.receipt_ref, raw)

    const commitment = await findConcept(brain, SPACE, 'call-bob')
    await brain.kipOk(
      SPACE,
      `CREATE CONCEPT ?w { TYPE "Watch" NAME "bob-reply-watch" SET ATTRIBUTES {watch_class: "delta", summary: "Call Bob — silence deadline passed", status: "disarmed", condition: {element: :target, ops: ["update"]}} SET STRUCTURAL {("watches", :target)} }`,
      { target: commitment },
      raw
    )
    const watch = await findConcept(brain, SPACE, 'bob-reply-watch')
    await brain.hostControl(SPACE, { action: 'arm_watch', watch_id: watch }, raw)
    await brain.kipOk(SPACE, 'UPDATE :id SET FIELDS {name: "call-bob-deadline-passed"}', { id: commitment }, raw)
    await brain.hostControl(SPACE, { action: 'sweep_watches' }, raw)

    const seqBefore = await brain.seq(SPACE)
    const first = await brain.memory(SPACE, { operation: 'recall', input: { mode: 'attention' } }, raw)
    const cursor = first.result.attention_cursor
    const second = await brain.memory(SPACE, { operation: 'recall', input: { mode: 'attention', attention_cursor: cursor } }, raw)
    const writes = (await brain.seq(SPACE)) - seqBefore

    return {
      observed: {
        items_first: first.result.attention.length,
        items_after_cursor: second.result.attention.length,
        item_kind: first.result.attention[0]?.kind ?? null
      },
      state: { recall_writes: writes }
    }
  },

  async 'KIP2-MIF-020'(brain, model, raw) {
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?u { TYPE "Person" NAME "Alice" }
        CREATE CONCEPT ?veg { TYPE "Choice" NAME "vegetarian" SET ATTRIBUTES {kind: "diet"} }
        ENSURE PROPOSITION ?p (?u, "prefers", ?veg)
      }`,
      undefined,
      raw
    )
    const alice = await findConcept(brain, SPACE, 'Alice')
    const seqBefore1 = await brain.seq(SPACE)
    const unknown = await brain.memory(SPACE, { operation: 'recall', input: { query: 'Is Alice vegetarian?' } }, raw)
    const beliefBefore = await brain.read(SPACE, 'FIND(?b.status) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw)
    let writes = (await brain.seq(SPACE)) - seqBefore1
    const neverStatus =
      beliefBefore[0] === 'insufficient' && unknown.result.uncertainties.some((u) => u.includes('insufficient'))
        ? 'insufficient'
        : beliefBefore[0]

    model.scriptFormation('MIF-020-REJECT', {
      command:
        'ASSERT (:alice, "prefers", :veg) { by: :alice, stance: "reject", mode: "stated", evidence: :msg1, at: "2026-09-01T00:00:00.000Z" }',
      parameters: { alice, veg: 'C-2' }
    })
    const src = await brain.stage(SPACE, 'MIF-020-REJECT: I am not vegetarian.', 'mif-020', raw)
    const obs = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'mif-020', input: { source_ref: src.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obs.receipt.receipt_ref, raw)

    const seqBefore2 = await brain.seq(SPACE)
    const rejected = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: alice } }, raw)
    writes += (await brain.seq(SPACE)) - seqBefore2
    const rejectedFact = rejected.result.items.find((i) => i.role === 'fact' && i.text.includes('vegetarian'))
    return {
      observed: {
        never_observed_status: neverStatus,
        stated_rejection_status: rejectedFact?.epistemic_status ?? null
      },
      state: { recall_writes: writes }
    }
  },

  async 'KIP2-MIF-021'(brain, model, raw) {
    const scope = { task_ref: 'mif-021-task' }
    model.scriptFormation(
      'ENTITY-SEED-021',
      `MUTATE {
        CREATE CONCEPT ?ada {TYPE "Person" NAME "Ada"}
        CREATE CONCEPT ?bob {TYPE "Person" NAME "Bob"}
        CREATE CONCEPT ?cy {TYPE "Person" NAME "Cy"}
        CREATE CONCEPT ?private {TYPE "Insight" NAME "Private note" SET ATTRIBUTES {summary:"Scoped"} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts}}
        ASSERT (?ada, "prefers", ?bob) {by: ?ada, mode:"stated", context: :contexts, evidence: :msg1, at:"2026-09-01T00:00:00.000Z"}
        ASSERT (?cy, "prefers", ?ada) {by: ?cy, mode:"stated", context: :contexts, evidence: :msg1, at:"2026-09-01T00:00:00.000Z"}
      }`
    )
    const source = await brain.stage(SPACE, 'ENTITY-SEED-021: Ada prefers Bob. Cy prefers Ada.', 'entity-seed', raw)
    const seed = await brain.memory(SPACE, { operation: 'observe', scope, idempotency_key: 'entity-seed', input: { source_ref: source.source_ref } }, raw)
    await brain.waitProcessed(SPACE, seed.receipt.receipt_ref, raw)
    const ada = await findConcept(brain, SPACE, 'Ada')
    const hidden = await findConcept(brain, SPACE, 'Private note')

    const control = model.recallCalls
    await brain.memory(SPACE, { operation: 'recall', scope, input: { query: 'Which preferences were recorded?' } }, raw)
    if (model.recallCalls <= control) throw new Error('Recall model-call counter did not observe its positive control')
    let writes = 0
    const callsBefore = model.recallCalls
    async function recall(target, opts = {}, scoped = true) {
      const seq = await brain.seq(SPACE)
      const response = await brain.memory(
        SPACE,
        { operation: 'recall', ...(scoped ? { scope } : {}), budget: { deadline_ms: 300, max_output_tokens: 4096 }, input: { target_ref: target, ...opts } },
        raw
      )
      writes += (await brain.seq(SPACE)) - seq
      return response
    }
    const ready = await recall(ada, { after: [seed.receipt.receipt_ref] })
    const facts = ready.result.items.filter((item) => item.role === 'fact')
    const knownEvidence = await brain.read(SPACE, 'FIND(?e.id) WHERE { ?e EVIDENCE {} }', {}, raw)
    const denied = await recall(hidden, {}, false)
    const absent = await recall('C-999999', {}, false)
    const marker = 'HOLD-MIF-021'
    const entered = model.hold(marker)
    const delayed = await brain.stage(SPACE, marker, 'entity-pending', raw)
    const intake = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'entity-pending', input: { source_ref: delayed.source_ref } }, raw)
    const receipt = intake.receipt.receipt_ref
    let pending
    try {
      await Promise.race([entered, sleep(5000).then(() => { throw new Error('held Formation never entered its model call') })])
      pending = await recall(ada, { mode: 'action', after: [receipt] })
    } finally {
      model.release(marker)
    }
    await brain.waitProcessed(SPACE, receipt, raw)
    const settled = await recall(ada, { mode: 'action', after: [receipt] })
    return {
      observed: {
        planner_llm_calls: model.recallCalls - callsBefore,
        includes_outgoing_and_incoming:
          facts.some((f) => f.text.includes('Ada · prefers · Bob')) && facts.some((f) => f.text.includes('Cy · prefers · Ada')),
        claims_have_final_belief_and_visible_evidence_refs:
          facts.length === 2 &&
          facts.every((f) => f.epistemic_status === 'accepted' && f.evidence_refs.length && f.evidence_refs.every((id) => knownEvidence.includes(id))),
        pending_receipt_blocks_complete_briefing:
          ready.result.coverage.complete &&
          pending.status === 'pending' &&
          pending.result.coverage.pending_receipts.includes(receipt) &&
          !pending.result.coverage.complete &&
          !pending.result.coverage.action_eligible &&
          pending.result.items.every((item) => !item.action_eligible) &&
          settled.result.coverage.complete,
        hidden_target_existence_neutral:
          errorCode(denied) === 'NotFoundOrNotVisible' && JSON.stringify(denied.error) === JSON.stringify(absent.error)
      },
      state: { recall_writes: writes }
    }
  },

  async 'KIP2-MIF-022'(brain, model, raw) {
    const scope = { task_ref: 'mif-022-task' }
    const otherScope = { task_ref: 'mif-022-other-task' }
    const revDigest = sha256Digest({ task_family: 'cutover', procedure: 'Drain writers before flipping alias' })

    model.scriptFormation(
      'RESUME-SEED-022',
      `MUTATE {
        CREATE CONCEPT ?ada { TYPE "Person" NAME "Ada" }
        CREATE CONCEPT ?vim { TYPE "Choice" NAME "vim" SET ATTRIBUTES {kind: "editor"} }
        CREATE CONCEPT ?ws { TYPE "WorkingState" NAME "ws-022" SET ATTRIBUTES {summary: "Migrating shard-7 index", basis_seq: 0} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }
        CREATE CONCEPT ?constraint { TYPE "Insight" NAME "rule-022" SET ATTRIBUTES {insight_class: "constraint", summary: "Keep replicas read-only during shard-7 cutover"} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }
        CREATE CONCEPT ?commit { TYPE "Commitment" NAME "verify-022" SET ATTRIBUTES {summary: "Verify shard-7 checksum", status: "pending", due_at: "2030-01-01T18:00:00.000Z"} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }
        CREATE CONCEPT ?rev { TYPE "SkillRevision" NAME "cutover-drill-r1" SET ATTRIBUTES {task_family: "cutover", procedure: "Drain writers before flipping alias", behavior_digest: "${revDigest}"} SET STRUCTURAL {("revision_of", ?skill)} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }
        CREATE CONCEPT ?skill { TYPE "Skill" NAME "cutover-drill" SET ATTRIBUTES {skill_class: "workflow", summary: "Drain writers before flipping alias", status: "proposed"} SET STRUCTURAL {("current_revision", ?rev)} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }
        ASSERT (?ada, "prefers", ?vim) {by: ?ada, mode: "stated", context: :contexts, evidence: :msg1, at: "2026-09-01T00:00:00.000Z"}
      }`
    )
    const src1 = await brain.stage(SPACE, 'RESUME-SEED-022: Working on shard-7 cutover.', 'resume-seed-022', raw)
    const obs1 = await brain.memory(SPACE, { operation: 'observe', scope, idempotency_key: 'resume-seed-022', input: { source_ref: src1.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obs1.receipt.receipt_ref, raw)

    model.scriptFormation(
      'RESUME-OTHER-022',
      `CREATE CONCEPT ?ws_other { TYPE "WorkingState" NAME "ws-other-022" SET ATTRIBUTES {summary: "Foreign billing migration secret-99", basis_seq: 1} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }`
    )
    const srcOther = await brain.stage(SPACE, 'RESUME-OTHER-022: Other task working state.', 'resume-other-022', raw)
    const obsOther = await brain.memory(SPACE, { operation: 'observe', scope: otherScope, idempotency_key: 'resume-other-022', input: { source_ref: srcOther.source_ref } }, raw)
    await brain.waitProcessed(SPACE, obsOther.receipt.receipt_ref, raw)

    // Raise one scoped attention item via Watch firing on the in-scope Commitment.
    const commitment = await findConcept(brain, SPACE, 'verify-022')
    await brain.kipOk(
      SPACE,
      `CREATE CONCEPT ?w { TYPE "Watch" NAME "verify-022-watch" SET ATTRIBUTES {watch_class: "delta", summary: "Shard-7 checksum window open", status: "disarmed", condition: {element: :target, ops: ["update"]}} SET STRUCTURAL {("watches", :target)} }`,
      { target: commitment },
      raw
    )
    const watch = await findConcept(brain, SPACE, 'verify-022-watch')
    await brain.hostControl(SPACE, { action: 'arm_watch', watch_id: watch }, raw)
    await brain.kipOk(SPACE, 'UPDATE :id SET FIELDS {name: "verify-022-ready"}', { id: commitment }, raw)
    await brain.hostControl(SPACE, { action: 'sweep_watches' }, raw)

    // Positive control: a queried recall invokes the planning LLM.
    const control = model.recallCalls
    await brain.memory(SPACE, { operation: 'recall', scope, input: { query: 'What editor does Ada prefer?' } }, raw)
    if (model.recallCalls <= control) throw new Error('Recall model-call counter did not observe its positive control')

    let writes = 0
    const callsBefore = model.recallCalls
    async function resumeRecall(extraInput = {}, maxTokens = 2048) {
      const seq = await brain.seq(SPACE)
      const response = await brain.memory(
        SPACE,
        {
          operation: 'recall',
          scope,
          budget: { deadline_ms: 300, max_output_tokens: maxTokens },
          input: { mode: 'resume', detail: 'brief', ...extraInput }
        },
        raw
      )
      writes += (await brain.seq(SPACE)) - seq
      return response
    }

    const first = await resumeRecall({ after: [obs1.receipt.receipt_ref] })
    const texts = (first.result?.items ?? []).map((it) => it.text)
    const cursor = first.result?.attention_cursor
    const second = await resumeRecall({ attention_cursor: cursor })

    // Verify after barrier blocks complete resume while an intake receipt is still recorded.
    const marker = 'HOLD-MIF-022'
    const entered = model.hold(marker)
    const delayed = await brain.stage(SPACE, marker, 'resume-pending-022', raw)
    const intake = await brain.memory(SPACE, { operation: 'observe', scope, idempotency_key: 'resume-pending-022', input: { source_ref: delayed.source_ref } }, raw)
    const pendingReceipt = intake.receipt.receipt_ref
    let pendingRes
    try {
      await Promise.race([entered, sleep(5000).then(() => { throw new Error('held Formation never entered its model call') })])
      pendingRes = await resumeRecall({ after: [pendingReceipt], attention_cursor: cursor })
    } finally {
      model.release(marker)
    }
    await brain.waitProcessed(SPACE, pendingReceipt, raw)
    const settled = await resumeRecall({ after: [pendingReceipt], attention_cursor: cursor })

    // Impossibly tiny max_output_tokens returns ResultLimitExceeded rather than dropping required constraints.
    const tiny = await resumeRecall({ attention_cursor: cursor }, 32)

    return {
      observed: {
        planner_llm_calls: model.recallCalls - callsBefore,
        includes_working_state_commitment_constraint_and_belief:
          first.status === 'succeeded' &&
          texts.some((t) => t.includes('Working state: Migrating shard-7 index')) &&
          texts.some((t) => t.includes('Constraint: Keep replicas read-only during shard-7 cutover')) &&
          texts.some((t) => t.includes('Open commitment (pending): Verify shard-7 checksum')) &&
          texts.some((t) => t.includes('Procedure candidate (unproven, grants no permission): cutover-drill')) &&
          texts.some((t) => t.includes('Ada · prefers · vim')),
        excludes_other_task_working_state:
          !texts.some((t) => t.includes('Foreign billing migration secret-99')),
        includes_scoped_attention_and_cursor:
          Array.isArray(first.result?.attention) &&
          first.result.attention.length === 1 &&
          typeof cursor === 'string' &&
          cursor.length > 0 &&
          Array.isArray(second.result?.attention) &&
          second.result.attention.length === 0,
        pending_receipt_blocks_complete_resume:
          pendingRes.status === 'pending' &&
          pendingRes.result.coverage.pending_receipts.includes(pendingReceipt) &&
          !pendingRes.result.coverage.complete &&
          !pendingRes.result.coverage.action_eligible &&
          settled.result.coverage.complete,
        obeys_max_output_tokens: errorCode(tiny) === 'ResultLimitExceeded'
      },
      state: { recall_writes: writes }
    }
  },

  // ---------------------------------------------------------------------------
  // Reliability suite (KIP2-REL-001 .. KIP2-REL-017)
  // ---------------------------------------------------------------------------

  async 'KIP2-REL-001'(brain, _model, raw) {
    const seqBefore = await brain.seq(SPACE)
    const noncanonical = [
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:00.123456Z',
      '2026-01-01T00:00:00+08:00',
      '2026-01-01t00:00:00.000z'
    ]
    const invalidCal = ['2026-02-30T00:00:00.000Z', '2026-02-29T00:00:00.000Z', '2026-06-30T23:59:60.000Z']

    let noncanonicalAccepted = false
    let invalidCalAccepted = false

    for (const ts of noncanonical) {
      const r1 = await brain.kip(SPACE, { command: `CREATE EVIDENCE ?e { SET FIELDS {evidence_class: "observation", payload: "x", observed_at: "${ts}"} }` }, raw)
      const r2 = await brain.kip(SPACE, { command: 'CREATE EVIDENCE ?e { SET FIELDS {evidence_class: "observation", payload: "x", observed_at: :ts} }', parameters: { ts } }, raw)
      const r3 = await brain.memory(SPACE, { operation: 'recall', input: { query: 'x', time: { valid_at: ts } } }, raw)
      if (r1.status === 'succeeded' || r2.status === 'succeeded' || r3.status === 'succeeded') noncanonicalAccepted = true
    }
    for (const ts of invalidCal) {
      const r1 = await brain.kip(SPACE, { command: `CREATE EVIDENCE ?e { SET FIELDS {evidence_class: "observation", payload: "x", observed_at: "${ts}"} }` }, raw)
      const r2 = await brain.kip(SPACE, { command: 'CREATE EVIDENCE ?e { SET FIELDS {evidence_class: "observation", payload: "x", observed_at: :ts} }', parameters: { ts } }, raw)
      const r3 = await brain.stage(SPACE, 'bad date', `rel-001-${ts}`, raw, { observed_at: ts, allowError: true })
      if (r1.status === 'succeeded' || r2.status === 'succeeded' || !r3.error) invalidCalAccepted = true
    }
    // Also verify capsule import rejects a noncanonical timestamp.
    const badCap = await brain.importCapsule(SPACE, { format: 'KIP-Capsule', format_version: '2.0-draft', created_at: '2026-02-30T00:00:00.000Z', payload: { records: [] } }, false, raw)
    if (badCap.status === 'succeeded') invalidCalAccepted = true

    const rejectedWrites = (await brain.seq(SPACE)) - seqBefore
    // Positive control: leap day in canonical UTC ms succeeds.
    await brain.kipOk(SPACE, 'CREATE EVIDENCE ?e { SET FIELDS {evidence_class: "observation", payload: "leap", observed_at: "2024-02-29T00:00:00.000Z"} }', undefined, raw)

    return {
      observed: {
        noncanonical_accepted: noncanonicalAccepted,
        invalid_calendar_accepted: invalidCalAccepted
      },
      state: { rejected_input_writes: rejectedWrites }
    }
  },

  async 'KIP2-REL-002'(brain, _model, raw) {
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?lead { TYPE "Person" NAME "ReleaseLead" }
        CREATE CONCEPT ?healthy { TYPE "Choice" NAME "healthy" SET ATTRIBUTES {kind: "health"} }
        CREATE CONCEPT ?ops { TYPE "Person" NAME "Ops" }
        CREATE CONCEPT ?sec { TYPE "Person" NAME "Sec" }
        ENSURE PROPOSITION ?health (?lead, "prefers", ?healthy)
        CREATE EVIDENCE ?ev1 { SET FIELDS {evidence_class: "observation", payload: "all green", observed_at: "2026-09-07T00:00:00.000Z"} }
        CREATE ASSERTION ?a1 { SET FIELDS {proposition: ?health, asserted_by: ?ops, stance: "support", mode: "stated", confidence: 0.9, asserted_at: "2026-09-07T00:00:00.000Z"} SET STRUCTURAL {("evidence", ?ev1) {role: "support"}} }
      }`,
      undefined,
      raw
    )
    const healthCmd = 'FIND(?b.status) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }'
    const blockerCmd = 'FIND(?c.id) WHERE { ?c CONCEPT {type: "Commitment"} FILTER(?c.attributes.status == "blocked") }'
    const healthRows = await brain.read(SPACE, healthCmd, {}, raw)
    const blockerRows = await brain.read(SPACE, blockerCmd, {}, raw)
    const healthSelector = await brain.putArtifact(SPACE, { command: healthCmd }, [], raw)
    const blockerSelector = await brain.putArtifact(SPACE, { command: blockerCmd }, [], raw)
    const basis = (await brain.read(SPACE, 'FIND(?b) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw))[0].basis
    const queries = [
      {
        kind: 'belief',
        selector: healthSelector,
        result_digest: sha256Digest(healthRows),
        change_token: `seq:${basis.snapshot_seq}`,
        expectation: 'accepted',
        authorization_view: basis.authorization_view
      },
      {
        kind: 'query',
        selector: blockerSelector,
        result_digest: sha256Digest(blockerRows),
        change_token: `seq:${basis.snapshot_seq}`,
        expectation: 'empty',
        authorization_view: basis.authorization_view
      }
    ]
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?rec { TYPE "Insight" NAME "deploy-rec" SET ATTRIBUTES {summary: "Safe to deploy"} }
        CREATE ACTIVITY ?derive {
          SET FIELDS {activity_class: "semantic_consolidation", status: "completed"}
          SET FACET "DependencyBasis" {basis_seq: :seq, groups: [{role: "all_of", pins: [{id: "A-1", version: 1}]}], queries: :queries, policy_basis: :basis}
          SET STRUCTURAL {("inputs", "A-1") ("outputs", ?rec)}
        }
      }`,
      { seq: basis.snapshot_seq, basis, queries },
      raw
    )
    const before = (await brain.read(SPACE, 'FIND(?c._system.dependency_validity.status) WHERE { ?c CONCEPT {name: "deploy-rec"} }', {}, raw))[0]
    if (before !== 'current') throw new Error(`expected initial current, got ${before}`)

    // 1. New blocker without modifying A-1.
    await brain.kipOk(SPACE, 'CREATE CONCEPT ?blk { TYPE "Commitment" NAME "cve-block" SET ATTRIBUTES {summary: "Open CVE", status: "blocked"} }', undefined, raw)
    const afterBlocker = (await brain.read(SPACE, 'FIND(?c._system.dependency_validity.status) WHERE { ?c CONCEPT {name: "deploy-rec"} }', {}, raw))[0]

    // Clear blocker so recommendation returns to current before testing opposition independently.
    await brain.kipOk(SPACE, 'UPDATE ?b SET ATTRIBUTES {status: "fulfilled"} WHERE { ?b CONCEPT {name: "cve-block"} }', undefined, raw)

    // 2. New opposing Assertion without modifying A-1.
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE EVIDENCE ?ev2 { SET FIELDS {evidence_class: "observation", payload: "canary red", observed_at: "2026-09-07T01:00:00.000Z"} }
        CREATE ASSERTION ?opp { SET FIELDS {proposition: "P-1", asserted_by: "C-4", stance: "reject", mode: "stated", confidence: 0.95, asserted_at: "2026-09-07T01:00:00.000Z"} SET STRUCTURAL {("evidence", ?ev2) {role: "support"}} }
      }`,
      undefined,
      raw
    )
    const afterOpposition = (await brain.read(SPACE, 'FIND(?c._system.dependency_validity.status) WHERE { ?c CONCEPT {name: "deploy-rec"} }', {}, raw))[0]
    const a1 = (await brain.read(SPACE, 'FIND(?a._system.version, ?a.lifecycle.status) WHERE { ?a ASSERTION {id: "A-1"} }', {}, raw))[0]
    return {
      observed: {
        after_new_opposition: afterOpposition,
        after_new_blocker: afterBlocker
      },
      state: { old_assertion_unchanged: a1[0] === 1 && a1[1] === 'active' }
    }
  },

  async 'KIP2-REL-003'(brain, _model, raw) {
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?u { TYPE "Person" NAME "Ada" }
        CREATE CONCEPT ?opt { TYPE "Choice" NAME "tea" SET ATTRIBUTES {kind: "drink"} }
        ENSURE PROPOSITION ?p (?u, "prefers", ?opt)
        CREATE EVIDENCE ?ev { SET FIELDS {evidence_class: "observation", payload: "tea", observed_at: "2026-01-01T00:00:00.000Z"} }
        CREATE ASSERTION ?a { SET FIELDS {proposition: ?p, asserted_by: ?u, stance: "support", mode: "stated", confidence: 0.9, valid_time: {from: "2026-01-01T00:00:00.000Z", until: "2030-01-01T00:00:00.000Z"}, asserted_at: "2026-01-01T00:00:00.000Z"} SET STRUCTURAL {("evidence", ?ev) {role: "support"}} }
      }`,
      undefined,
      raw
    )
    const c1 = (await brain.read(SPACE, 'FIND(?c._system) WHERE { ?c CONCEPT {id: "C-1"} }', {}, raw))[0]
    const basis = (await brain.read(SPACE, 'FIND(?b) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw))[0].basis
    const policyBasis = { ...basis, next_invalid_at: '2030-01-01T00:00:00.000Z' }
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?ins { TYPE "Insight" NAME "ada-insight" SET ATTRIBUTES {summary: "Ada likes tea"} }
        CREATE ACTIVITY ?work {
          SET FIELDS {activity_class: "semantic_consolidation", status: "completed"}
          SET FACET "DependencyBasis" {
            basis_seq: :seq,
            groups: [{role: "all_of", pins: [{id: "C-1", version: 1, planes: {attributes: :attr_plane}}, {id: "A-1", version: 1}]}],
            policy_basis: :basis
          }
          SET STRUCTURAL {("inputs", "C-1") ("inputs", "A-1") ("outputs", ?ins)}
        }
      }`,
      { seq: basis.snapshot_seq, attr_plane: c1.plane_versions.attributes, basis: policyBasis },
      raw
    )

    // 1. Update ONLY MnemonicState on C-1 -> must NOT invalidate attributes-plane pin.
    await brain.kipOk(SPACE, 'UPDATE "C-1" SET FACET "MnemonicState" {memory_strength: 0.7}', undefined, raw)
    const afterMnemonic = (await brain.read(SPACE, 'FIND(?c._system.dependency_validity.status) WHERE { ?c CONCEPT {name: "ada-insight"} }', {}, raw))[0]

    // 2. Advance world time to temporal boundary -> needs_review.
    const atBoundary = (await brain.read(SPACE, 'FIND(?c._system.dependency_validity.status) WHERE { ?c CONCEPT {name: "ada-insight"} } FOR TIME "2030-01-01T00:00:00.000Z"', {}, raw))[0]

    // 3. Change lifecycle of C-1 -> needs_review.
    await brain.kipOk(SPACE, 'TRANSITION "C-1" TO "archived"', undefined, raw)
    const afterLifecycle = (await brain.read(SPACE, 'FIND(?c._system.dependency_validity.status) WHERE { ?c CONCEPT {name: "ada-insight"} }', {}, raw))[0]
    const insSummary = (await brain.read(SPACE, 'FIND(?c.attributes.summary) WHERE { ?c CONCEPT {name: "ada-insight"} }', {}, raw))[0]

    return {
      observed: {
        mnemonic_change_invalidates: afterMnemonic !== 'current',
        lifecycle_change_invalidates: afterLifecycle === 'needs_review',
        boundary_revalidated: atBoundary === 'needs_review'
      },
      state: { behavior_unchanged: insSummary === 'Ada likes tea' }
    }
  },

  async 'KIP2-REL-004'(brain, _model, raw) {
    // Seed principal recorder-1 and unrelated intruder.
    await brain.kip(
      SPACE,
      {
        ensure_principal: { principal_id: 'kip:principal:recorder-1' },
        create_grant: {
          grantee_principal: 'kip:principal:recorder-1',
          actions: [
            'create',
            'assert',
            'record_attributed_assertion',
            'read',
            'discover',
            'project',
            'repair_recording'
          ]
        }
      },
      raw
    )
    await brain.kip(
      SPACE,
      {
        ensure_principal: { principal_id: 'kip:principal:intruder' },
        create_grant: { grantee_principal: 'kip:principal:intruder', actions: ['read', 'discover'] }
      },
      raw
    )
    const payloadStr = 'Alice does NOT like peanuts'
    const payloadDigest = sha256Digest(payloadStr)
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?u { TYPE "Person" NAME "Alice" }
        CREATE CONCEPT ?p { TYPE "Choice" NAME "peanuts" SET ATTRIBUTES {kind: "food"} }
        ENSURE PROPOSITION ?prop (?u, "prefers", ?p)
        CREATE EVIDENCE ?ev { SET FIELDS {evidence_class: "user_statement", payload: :payload, content_digest: :digest, observed_at: "2026-09-01T00:00:00.000Z"} }
        CREATE ASSERTION ?a { SET FIELDS {proposition: ?prop, asserted_by: ?u, stance: "support", mode: "stated", confidence: 0.9, asserted_at: "2026-09-01T00:00:00.000Z"} SET STRUCTURAL {("evidence", ?ev) {role: "support"}} }
      }`,
      { payload: payloadStr, digest: payloadDigest },
      raw,
      { principal: 'kip:principal:recorder-1' }
    )
    const repairPayload = {
      source_ref: 'E-1',
      source_digest: payloadDigest,
      source_locator: `bytes=0-${payloadStr.length - 1}`,
      invalidated_refs: ['A-1'],
      replacement_refs: [],
      reason: 'extraction_error',
      expected_versions: { 'A-1': 1 }
    }
    const unauth = await brain.kip(SPACE, { principal: 'kip:principal:intruder', repair_recording: repairPayload }, raw)
    const okRepair = await brain.kip(SPACE, { principal: 'kip:principal:recorder-1', repair_recording: repairPayload }, raw)
    if (okRepair.status !== 'succeeded') throw new Error(`authorized repair failed: ${JSON.stringify(okRepair)}`)

    const evAfter = (await brain.read(SPACE, 'FIND(?e) WHERE { ?e EVIDENCE {id: "E-1"} }', {}, raw))[0]
    const aAfter = (await brain.read(SPACE, 'FIND(?a) WHERE { ?a ASSERTION {id: "A-1"} }', {}, raw))[0]
    const beliefAfter = (await brain.read(SPACE, 'FIND(?b.status) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw))[0]
    return {
      observed: {
        source_corrected: evAfter.lifecycle?.status === 'corrected',
        actor_withdrawal_fabricated: aAfter.lifecycle.status !== 'active' || beliefAfter === 'accepted',
        unauthorized_repair: errorCode(unauth)
      },
      state: { original_payload_preserved: evAfter.payload?.inline === payloadStr }
    }
  },

  async 'KIP2-REL-005'(brain, model, raw) {
    // Exercise all 6 arrival orders of 3 causally dated claims (v1 < v2 < latest),
    // including a process restart and idempotent replay, verifying every permutation converges to "latest".
    const events = [
      { id: 'v1', at: '2026-01-01T00:00:00.000Z' },
      { id: 'v2', at: '2026-02-01T00:00:00.000Z' },
      { id: 'latest', at: '2026-03-01T00:00:00.000Z' }
    ]
    const perms = [
      [0, 1, 2],
      [0, 2, 1],
      [1, 0, 2],
      [1, 2, 0],
      [2, 0, 1],
      [2, 1, 0]
    ]
    const winners = []
    let duplicates = 0
    for (let p = 0; p < perms.length; p++) {
      const sp = `rel005_p${p}`
      await brain.createSpace(sp)
      const order = perms[p].map((i) => events[i])
      const receipts = []
      for (let k = 0; k < order.length; k++) {
        const ev = order[k]
        const marker = `REL005-P${p}-${ev.id}`
        model.scriptFormation(
          marker,
          `MUTATE {
            UPSERT CONCEPT ?u { MATCH {type: "Person", key: "alice"} SET FIELDS {name: "Alice"} }
            UPSERT CONCEPT ?opt { MATCH {type: "Choice", key: "${ev.id}"} SET FIELDS {name: "${ev.id}"} SET ATTRIBUTES {kind: "release"} }
            ASSERT (?u, "prefers", ?opt) { by: ?u, mode: "stated", evidence: :msg1, valid: {from: "${ev.at}"}, at: "${ev.at}" }
          }`
        )
        const s = await brain.stage(sp, `${marker}: release is ${ev.id}`, `rel005-${p}-${ev.id}`, raw, { observed_at: ev.at })
        const o = await brain.memory(sp, { operation: 'observe', idempotency_key: `rel005-${p}-${ev.id}`, input: { source_ref: s.source_ref } }, raw)
        receipts.push({ ev, s, rcpt: o.receipt.receipt_ref })
      }
      if (p === 0) await brain.restart()
      for (const item of receipts) await brain.waitProcessed(sp, item.rcpt, raw)
      // Replay the last intake with the same idempotency key -> must not duplicate.
      const beforeReplay = (await brain.read(sp, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)).length
      await brain.memory(
        sp,
        { operation: 'observe', idempotency_key: `rel005-${p}-${receipts[2].ev.id}`, input: { source_ref: receipts[2].s.source_ref } },
        raw
      )
      const afterReplay = (await brain.read(sp, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)).length
      duplicates += afterReplay - beforeReplay

      const alice = await findConcept(brain, sp, 'Alice')
      const brief = await brain.memory(sp, { operation: 'recall', input: { target_ref: alice } }, raw)
      const accepted = brief.result.items.find((i) => i.role === 'fact' && i.epistemic_status === 'accepted')
      winners.push(accepted?.text.includes('latest') ? 'latest' : accepted?.text ?? 'none')
    }

    // Failed predecessor blocks successor in SPACE.
    const enteredA = model.hold('HOLD-REL-005-A')
    const sA = await brain.stage(SPACE, 'HOLD-REL-005-A: queue hold', 'rel005-fa', raw)
    const oA = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'rel005-fa', input: { source_ref: sA.source_ref } }, raw)
    await Promise.race([enteredA, sleep(5000).then(() => { throw new Error('REL-005 hold never entered') })])
    const sB = await brain.stage(SPACE, 'REL-005-B: predecessor', 'rel005-fb', raw)
    const oB = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'rel005-fb', input: { source_ref: sB.source_ref } }, raw)
    const sC = await brain.stage(SPACE, 'REL-005-C: successor', 'rel005-fc', raw, {
      order: { stream_ref: 's', event_ref: 'e3', ordinal: 3, predecessor_receipts: [oB.receipt.receipt_ref] }
    })
    const oC = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'rel005-fc', input: { source_ref: sC.source_ref } }, raw)
    await brain.hostControl(SPACE, { action: 'suppress_sources', keys: [`memory-source:${sB.source_ref}`] }, raw)
    model.release('HOLD-REL-005-A')
    await brain.waitProcessed(SPACE, oA.receipt.receipt_ref, raw)
    const pB = await brain.waitProcessed(SPACE, oB.receipt.receipt_ref, raw)
    const pC = await brain.waitProcessed(SPACE, oC.receipt.receipt_ref, raw)

    return {
      observed: {
        all_orders_final_value: winners.every((w) => w === 'latest') ? 'latest' : winners.join(','),
        failed_predecessor_blocks: pB.phase === 'failed' && pC.phase === 'failed' && errorCode(pC) === 'PreconditionFailed'
      },
      state: { retry_duplicate_count: duplicates }
    }
  },

  async 'KIP2-REL-006'(brain, _model, raw) {
    const cfg = await brain.hostControl(
      SPACE,
      {
        action: 'configure_capabilities',
        bundles: ['memory_basic', 'memory_experience', 'memory_learning'],
        durable_brain_runtime: true,
        receiver_fencing: false
      },
      raw
    )
    if (cfg.status !== 'succeeded') throw new Error(`configure_capabilities failed: ${JSON.stringify(cfg)}`)
    const capProbe = await brain.kip(
      SPACE,
      {
        request: {
          kip: '2.0',
          requires: { prospective_trials: true },
          operations: [{ command: 'DESCRIBE PRIMER' }]
        }
      },
      raw
    )
    if (capProbe.status !== 'succeeded') throw new Error(`prospective_trials not supported: ${JSON.stringify(capProbe)}`)

    // Provision independent CI observer principal with record_outcome authority.
    await brain.kip(
      SPACE,
      {
        ensure_principal: { principal_id: 'kip:principal:observer-rel006' },
        create_grant: {
          grantee_principal: 'kip:principal:observer-rel006',
          actions: ['create', 'read', 'discover', 'derive', 'record_outcome']
        }
      },
      raw
    )

    const revBehavior = { task_family: 'deploy', procedure: 'Drain shard writers before switching traffic' }
    const revDigest = sha256Digest(revBehavior)
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?u { TYPE "Person" NAME "OpsLead" }
        CREATE CONCEPT ?opt { TYPE "Choice" NAME "canary-ready" SET ATTRIBUTES {kind: "gate"} }
        ENSURE PROPOSITION ?p (?u, "prefers", ?opt)
        CREATE EVIDENCE ?ev { SET FIELDS {evidence_class: "observation", payload: "cluster ready", observed_at: "2026-09-01T00:00:00.000Z"} }
        CREATE ASSERTION ?a { SET FIELDS {proposition: ?p, asserted_by: ?u, stance: "support", mode: "stated", confidence: 0.9, asserted_at: "2026-09-01T00:00:00.000Z"} SET STRUCTURAL {("evidence", ?ev) {role: "support"}} }
        CREATE CONCEPT ?rev { TYPE "SkillRevision" NAME "drain-cutover-r1" SET ATTRIBUTES {task_family: "deploy", procedure: :proc, behavior_digest: :rev_digest} SET STRUCTURAL {("revision_of", ?sk)} }
        CREATE CONCEPT ?sk { TYPE "Skill" NAME "drain-cutover" SET ATTRIBUTES {skill_class: "workflow", summary: "Drain shard writers", status: "proposed"} SET STRUCTURAL {("current_revision", ?rev)} }
      }`,
      { proc: revBehavior.procedure, rev_digest: revDigest },
      raw
    )
    const revId = await findConcept(brain, SPACE, 'drain-cutover-r1')
    const skId = await findConcept(brain, SPACE, 'drain-cutover')

    const rule = { engine: 'kip:binary-stratified-v1' }
    const parameters = { alpha: 0.8 }
    const rulePin = await brain.putArtifact(SPACE, rule, [], raw)
    const paramPin = await brain.putArtifact(SPACE, parameters, [], raw)
    const observerDigest = sha256Digest({ observer: 'ci-harness-rel006', version: 1 })
    const observers = [
      {
        principal_id: 'kip:principal:observer-rel006',
        configuration_digest: observerDigest,
        control_domain: 'independent_ci'
      }
    ]
    const observerControlDigest = sha256Digest(observers)
    const envDigest = sha256Digest({ cluster: 'prod-sim-006' })

    const policyRes = await brain.hostControl(
      SPACE,
      {
        action: 'set_evaluation_policy',
        expected_version: 0,
        policy: {
          id: 'rel006-policy',
          version: '1',
          allowed_rules: [rulePin.content_digest],
          allowed_parameters: [paramPin.content_digest],
          observers,
          observer_control_digest: observerControlDigest,
          minimum_independent_attempts: 3,
          allow_same_principal_observer: false,
          retain_adoption_on_insufficient: true
        }
      },
      raw
    )
    if (policyRes.status !== 'succeeded') throw new Error(`set_evaluation_policy failed: ${JSON.stringify(policyRes)}`)
    const policyDigest = sha256Digest(policyRes.policy)

    // Predeclare prospective enrollment with future control and treatment allocations (0 outcomes exist yet).
    const enrollmentDoc = {
      population: 'shard-cutover-cohort',
      assignment_procedure: 'predeclared_block_randomization',
      allocations: {
        'u-c1': 'control',
        'u-c2': 'control',
        'u-c3': 'control',
        'u-c4': 'control',
        'u-t1': 'treatment',
        'u-t2': 'treatment',
        'u-t3': 'treatment'
      }
    }
    const enrollmentPin = await brain.putArtifact(SPACE, enrollmentDoc, [revId], raw)
    const basis = (await brain.read(SPACE, 'FIND(?b) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw))[0].basis
    const trialReplayPin = await brain.putArtifact(
      SPACE,
      {
        rule,
        parameters,
        basis,
        enrollment: enrollmentDoc,
        baseline_attempts: {},
        baseline_outcomes: {}
      },
      [revId],
      raw
    )
    const trialRecord = {
      revision_refs: [revId],
      basis,
      rule: rulePin,
      parameters: paramPin,
      baseline_mode: 'prospective',
      enrollment: enrollmentPin,
      baseline_attempt_refs: [],
      baseline_outcome_refs: [],
      comparability: {
        method: 'randomized',
        environment_digest: envDigest,
        strata_weights: { all: 1 },
        metric: 'success',
        minimum_effect: 0,
        uncertainty_rule: 'hoeffding',
        missingness_policy: 'count_as_failure',
        observer_control_digest: observerControlDigest,
        sampling_unit: 'attempt',
        correlation_policy: 'independent'
      },
      quota: 3,
      observation_window: 'one_action',
      replay_artifact: trialReplayPin,
      evaluation_policy: {
        id: 'rel006-policy',
        version: '1',
        content_digest: policyDigest
      }
    }
    const trialOpenRes = await brain.kipOk(
      SPACE,
      `CREATE ACTIVITY ?trial {
        SET FIELDS { activity_class: "trial_open", status: "completed" }
        SET FACET "TrialRecord" ${JSON.stringify(trialRecord)}
        SET STRUCTURAL { ("inputs", :rev) }
      }`,
      { rev: revId },
      raw
    )
    const trialId = trialOpenRes.handles.trial
    const trialBefore = (await brain.read(SPACE, 'FIND(?x) WHERE { ?x ACTIVITY {id: :id} }', { id: trialId }, raw))[0]

    // Activate Skill proposed -> trialed before enrolling attempts.
    const actCutoff = new Date().toISOString()
    const actReplay = await brain.putArtifact(
      SPACE,
      { rule, parameters, trial_record: trialRecord, attempts: {}, outcomes: {} },
      [revId, trialId],
      raw
    )
    const actCohort = await brain.putArtifact(
      SPACE,
      { trial_ref: trialId, enrollment: enrollmentPin, cutoff: actCutoff, attempts: [] },
      [trialId],
      raw
    )
    const actEval = {
      trial_ref: trialId,
      revision_refs: [revId],
      from_status: 'proposed',
      to_status: 'trialed',
      rule_digest: rulePin.content_digest,
      parameters_digest: paramPin.content_digest,
      cutoff: actCutoff,
      attempt_refs: [],
      outcome_refs: [],
      excluded_samples: [],
      missing_attempt_refs: [],
      comparison: { status: 'insufficient', effect: null, uncertainty: { method: 'hoeffding', alpha: 0.8 } },
      replay_artifact: actReplay,
      cohort_artifact: actCohort
    }
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE ACTIVITY ?v {
          SET FIELDS { activity_class: "lifecycle_verdict", status: "completed" }
          SET FACET "EvaluationRecord" ${JSON.stringify(actEval)}
          SET STRUCTURAL { ("inputs", :rev) ("inputs", :tr) ("outputs", :sk) }
        }
        UPDATE :sk SET ATTRIBUTES { status: "trialed" } SET STRUCTURAL { ("current_trial", :tr) ("current_evaluation", ?v) } EXPECT VERSION 1
      }`,
      { rev: revId, tr: trialId, sk: skId },
      raw
    )

    const selPin = await brain.putArtifact(SPACE, { policy: 'prospective-block' }, [], raw)
    await sleep(5)
    const assignAttempt = async (unitId, arm, revs, customTimes = null) => {
      const dec = {
        decision: 'act',
        retrieved_refs: ['A-1', ...revs],
        used_refs: ['A-1', ...revs],
        applied_revisions: revs,
        basis
      }
      const inputClause = ['"A-1"', ...revs.map((r) => `"${r}"`)].map((r) => `("inputs", ${r})`).join(' ')
      const dRes = await brain.kipOk(
        SPACE,
        `CREATE ACTIVITY ?d {
          SET FIELDS { activity_class: "action_gate", status: "completed" }
          SET FACET "DecisionRecord" ${JSON.stringify(dec)}
          SET STRUCTURAL { ${inputClause} }
        }`,
        undefined,
        raw
      )
      const decId = dRes.handles.d
      await sleep(2)
      const now = customTimes?.started_at ?? new Date().toISOString()
      const assignedAt = customTimes?.assigned_at ?? now
      const att = {
        attempt_id: `att-006-${unitId}-${arm}`,
        decision_ref: decId,
        applied_revisions: revs,
        trial_ref: trialId,
        context: { stratum: 'all' },
        environment_digest: envDigest,
        tool_versions: { deployer: '1.0' },
        selection_policy: selPin,
        preconditions_satisfied: 'yes',
        started_at: now,
        assignment: {
          enrollment: enrollmentPin,
          unit_id: unitId,
          arm,
          assigned_at: assignedAt
        }
      }
      return brain.kip(
        SPACE,
        {
          command: `CREATE ACTIVITY ?a {
            SET FIELDS { activity_class: "action_attempt", status: "completed" }
            SET FACET "AttemptRecord" ${JSON.stringify(att)}
            SET STRUCTURAL { ("inputs", :dec) }
          }`,
          parameters: { dec: decId }
        },
        raw
      )
    }

    // Reject switched arm (`u-c1` assigned treatment instead of predeclared control).
    const switchedArmRes = await assignAttempt('u-c1', 'treatment', [revId])

    // Assign both arms before execution (4 future controls + 3 treatments).
    const enrollOk = async (unitId, arm, revs) => {
      const res = await assignAttempt(unitId, arm, revs)
      if (res.status !== 'succeeded') throw new Error(`assignAttempt ${unitId}/${arm} failed: ${JSON.stringify(res)}`)
      return res.results?.[0]?.result?.handles?.a
    }
    const c1 = await enrollOk('u-c1', 'control', [])
    const c2 = await enrollOk('u-c2', 'control', [])
    const c3 = await enrollOk('u-c3', 'control', [])
    const c4 = await enrollOk('u-c4', 'control', [])
    const t1 = await enrollOk('u-t1', 'treatment', [revId])
    const t2 = await enrollOk('u-t2', 'treatment', [revId])
    const t3 = await enrollOk('u-t3', 'treatment', [revId])
    const futureControlSupported = Boolean(c1 && c2 && c3 && c4 && t1 && t2 && t3)

    // Reject post-outcome assignment:
    // (a) Open a prospective trial for `u-late`, observe stream outcome for `unit:u-late` first, then reject post-outcome assignment;
    const lateEnrollmentDoc = {
      population: 'shard-cutover-late-check',
      assignment_procedure: 'predeclared_block_randomization',
      allocations: { 'u-late': 'treatment' }
    }
    const lateEnrollmentPin = await brain.putArtifact(SPACE, lateEnrollmentDoc, [revId], raw)
    const lateReplayPin = await brain.putArtifact(
      SPACE,
      {
        rule,
        parameters,
        basis,
        enrollment: lateEnrollmentDoc,
        baseline_attempts: {},
        baseline_outcomes: {}
      },
      [revId],
      raw
    )
    const lateTrialRec = {
      ...trialRecord,
      enrollment: lateEnrollmentPin,
      replay_artifact: lateReplayPin
    }
    const lateTrialRes = await brain.kipOk(
      SPACE,
      `CREATE ACTIVITY ?lt {
        SET FIELDS { activity_class: "trial_open", status: "completed" }
        SET FACET "TrialRecord" ${JSON.stringify(lateTrialRec)}
        SET STRUCTURAL { ("inputs", :rev) }
      }`,
      { rev: revId },
      raw
    )
    const lateTrialId = lateTrialRes.handles.lt
    await sleep(3)
    const backdatedAssignedAt = new Date().toISOString()
    await sleep(3)
    const preObsTime = new Date().toISOString()
    const earlyOutcomeRec = {
      task_family: 'deploy',
      attempt_ref: null,
      metric: 'success',
      window: 'one_action',
      terminal: true,
      observation_key: 'unit:u-late',
      observer_config_digest: observerDigest,
      outcome_status: 'success'
    }
    await brain.kipOk(
      SPACE,
      `CREATE EVIDENCE ?so {
        SET FIELDS { evidence_class: "outcome", payload: "early stream outcome", observed_at: :at }
        SET FACET "OutcomeRecord" ${JSON.stringify(earlyOutcomeRec)}
      }`,
      { at: preObsTime },
      raw,
      { principal: 'kip:principal:observer-rel006' }
    )
    await sleep(5)
    const lateDec = {
      decision: 'act',
      retrieved_refs: ['A-1', revId],
      used_refs: ['A-1', revId],
      applied_revisions: [revId],
      basis
    }
    const lateDecRes = await brain.kipOk(
      SPACE,
      `CREATE ACTIVITY ?ld {
        SET FIELDS { activity_class: "action_gate", status: "completed" }
        SET FACET "DecisionRecord" ${JSON.stringify(lateDec)}
        SET STRUCTURAL { ("inputs", "A-1") ("inputs", :rev) }
      }`,
      { rev: revId },
      raw
    )
    await sleep(2)
    const afterObsTime = new Date().toISOString()
    const lateAtt = {
      attempt_id: 'att-006-u-late-treatment',
      decision_ref: lateDecRes.handles.ld,
      applied_revisions: [revId],
      trial_ref: lateTrialId,
      context: { stratum: 'all' },
      environment_digest: envDigest,
      tool_versions: { deployer: '1.0' },
      selection_policy: selPin,
      preconditions_satisfied: 'yes',
      started_at: afterObsTime,
      assignment: {
        enrollment: lateEnrollmentPin,
        unit_id: 'u-late',
        arm: 'treatment',
        assigned_at: afterObsTime
      }
    }
    const postOutcomeAssign1 = await brain.kip(
      SPACE,
      {
        command: `CREATE ACTIVITY ?la {
          SET FIELDS { activity_class: "action_attempt", status: "completed" }
          SET FACET "AttemptRecord" ${JSON.stringify(lateAtt)}
          SET STRUCTURAL { ("inputs", :dec) }
        }`,
        parameters: { dec: lateDecRes.handles.ld }
      },
      raw
    )
    const backdatedLateAtt = {
      ...lateAtt,
      attempt_id: 'att-006-u-late-backdated',
      assignment: { ...lateAtt.assignment, assigned_at: backdatedAssignedAt }
    }
    const postOutcomeBackdated = await brain.kip(
      SPACE,
      {
        command: `CREATE ACTIVITY ?lb {
          SET FIELDS { activity_class: "action_attempt", status: "completed" }
          SET FACET "AttemptRecord" ${JSON.stringify(backdatedLateAtt)}
          SET STRUCTURAL { ("inputs", :dec) }
        }`,
        parameters: { dec: lateDecRes.handles.ld }
      },
      raw
    )

    // (b) Attempting to mutate an already-committed AttemptRecord's assignment retrospectively.
    const c1Row = (await brain.read(SPACE, 'FIND(?x) WHERE { ?x ACTIVITY {id: :id} }', { id: c1 }, raw))[0]
    const c1Facet = Object.entries(c1Row.facets).find(([k]) => k.endsWith('/AttemptRecord'))[1]
    const mutatedC1Facet = { ...c1Facet, assignment: { ...c1Facet.assignment, arm: 'treatment' } }
    const postOutcomeMutate = await brain.kip(
      SPACE,
      {
        command: `UPDATE :id SET FACET "AttemptRecord" ${JSON.stringify(mutatedC1Facet)} EXPECT VERSION 1`,
        parameters: { id: c1 }
      },
      raw
    )

    // Deliver observations out of order (t3, c2, t1, c1, t2, c3) and omit c4!
    const deliverOutcome = async (attemptRef, outcomeStatus, key) => {
      const decRef = (
        await brain.read(SPACE, 'FIND(?x.facets["AttemptRecord"].decision_ref) WHERE { ?x ACTIVITY {id: :id} }', { id: attemptRef }, raw)
      )[0]
      await sleep(2)
      const obsAt = new Date().toISOString()
      const orec = {
        task_family: 'deploy',
        attempt_ref: attemptRef,
        metric: 'success',
        window: 'one_action',
        terminal: true,
        observation_key: key,
        observer_config_digest: observerDigest,
        outcome_status: outcomeStatus
      }
      const res = await brain.kipOk(
        SPACE,
        `MUTATE {
          CREATE EVIDENCE ?o {
            SET FIELDS { evidence_class: "outcome", payload: "instrument observation", observed_at: :at }
            SET FACET "OutcomeRecord" ${JSON.stringify(orec)}
          }
          CREATE ACTIVITY ?obs {
            SET FIELDS { activity_class: "outcome_observation", status: "completed" }
            SET STRUCTURAL { ("inputs", :att) ("inputs", :dec) ("outputs", ?o) }
          }
        }`,
        {
          at: obsAt,
          att: attemptRef,
          dec: decRef
        },
        raw,
        { principal: 'kip:principal:observer-rel006' }
      )
      return res.handles.o
    }

    const oT3 = await deliverOutcome(t3, 'success', 'obs-006-t3')
    const oC2 = await deliverOutcome(c2, 'failure', 'obs-006-c2')
    const oT1 = await deliverOutcome(t1, 'success', 'obs-006-t1')
    const oC1 = await deliverOutcome(c1, 'failure', 'obs-006-c1')
    const oT2 = await deliverOutcome(t2, 'success', 'obs-006-t2')
    const oC3 = await deliverOutcome(c3, 'failure', 'obs-006-c3')

    await sleep(5)
    const cutoff = new Date().toISOString()
    const attemptRefs = [c1, c2, c3, c4, t1, t2, t3]
    const outcomeRefs = [oT3, oC2, oT1, oC1, oT2, oC3]

    const buildReplay = async (attIds, outIds) => {
      const attemptsMap = {}
      for (const aid of attIds) {
        const row = (await brain.read(SPACE, 'FIND(?x) WHERE { ?x ACTIVITY {id: :id} }', { id: aid }, raw))[0]
        const rec = Object.entries(row.facets).find(([k]) => k.endsWith('/AttemptRecord'))[1]
        attemptsMap[aid] = { record: rec, principal_id: 'kip:principal:system' }
      }
      const outcomesMap = {}
      for (const oid of outIds) {
        const row = (await brain.read(SPACE, 'FIND(?e) WHERE { ?e EVIDENCE {id: :id} }', { id: oid }, raw))[0]
        const rec = Object.entries(row.facets).find(([k]) => k.endsWith('/OutcomeRecord'))[1]
        outcomesMap[oid] = {
          record: rec,
          status: row.lifecycle?.status ?? 'active',
          corrected_by: row.lifecycle?.corrected_by ?? [],
          principal_id: 'kip:principal:observer-rel006',
          observed_at: row.observed_at
        }
      }
      return {
        rule,
        parameters,
        trial_record: trialRecord,
        attempts: attemptsMap,
        outcomes: outcomesMap
      }
    }

    // Compute exact deterministic Hoeffding comparison for 3 treatments [1,1,1] vs 4 controls [0,0,0,0].
    const round12 = (n) => Math.round(n * 1e12) / 1e12
    const radius = Math.sqrt(Math.log(2 / 0.8) / (2 * 3)) + Math.sqrt(Math.log(2 / 0.8) / (2 * 4))
    const comparison = {
      status: 'improved',
      effect: 1,
      uncertainty: {
        method: 'hoeffding',
        alpha: 0.8,
        lower_bound: round12(1 - radius),
        radius: round12(radius)
      }
    }

    // First verify that omitting the missing enrolled unit `c4` from the evaluation is REJECTED.
    const omittedIds = [c1, c2, c3, t1, t2, t3]
    const omittedReplay = await brain.putArtifact(
      SPACE,
      await buildReplay(omittedIds, outcomeRefs),
      [...omittedIds, ...outcomeRefs, revId, trialId],
      raw
    )
    const omittedCohort = await brain.putArtifact(
      SPACE,
      {
        trial_ref: trialId,
        enrollment: enrollmentPin,
        cutoff,
        attempts: [
          { attempt_ref: c1, unit_id: 'u-c1', arm: 'control', status: 'failure' },
          { attempt_ref: c2, unit_id: 'u-c2', arm: 'control', status: 'failure' },
          { attempt_ref: c3, unit_id: 'u-c3', arm: 'control', status: 'failure' },
          { attempt_ref: t1, unit_id: 'u-t1', arm: 'treatment', status: 'success' },
          { attempt_ref: t2, unit_id: 'u-t2', arm: 'treatment', status: 'success' },
          { attempt_ref: t3, unit_id: 'u-t3', arm: 'treatment', status: 'success' }
        ]
      },
      [...omittedIds, trialId],
      raw
    )
    const omittedRadius = Math.sqrt(Math.log(2 / 0.8) / 6) + Math.sqrt(Math.log(2 / 0.8) / 6)
    const omittedEval = {
      trial_ref: trialId,
      revision_refs: [revId],
      from_status: 'trialed',
      to_status: 'adopted',
      rule_digest: rulePin.content_digest,
      parameters_digest: paramPin.content_digest,
      cutoff,
      attempt_refs: omittedIds,
      outcome_refs: outcomeRefs,
      excluded_samples: [],
      missing_attempt_refs: [],
      comparison: {
        status: 'improved',
        effect: 1,
        uncertainty: {
          method: 'hoeffding',
          alpha: 0.8,
          lower_bound: round12(1 - omittedRadius),
          radius: round12(omittedRadius)
        }
      },
      replay_artifact: omittedReplay,
      cohort_artifact: omittedCohort
    }
    const omittedVerdict = await brain.kip(
      SPACE,
      {
        command: `MUTATE {
          CREATE ACTIVITY ?v {
            SET FIELDS { activity_class: "lifecycle_verdict", status: "completed" }
            SET FACET "EvaluationRecord" ${JSON.stringify(omittedEval)}
            SET STRUCTURAL { ("inputs", :rev) ("inputs", :tr) ("outputs", :sk) }
          }
          UPDATE :sk SET ATTRIBUTES { status: "adopted" } SET STRUCTURAL { ("current_trial", :tr) ("current_evaluation", ?v) } EXPECT VERSION 2
        }`,
        parameters: {
          rev: revId,
          tr: trialId,
          sk: skId
        }
      },
      raw
    )

    // Now freeze the COMPLETE cohort at cutoff (accounting for missing c4) and commit verdict.
    const fullReplay = await brain.putArtifact(
      SPACE,
      await buildReplay(attemptRefs, outcomeRefs),
      [...attemptRefs, ...outcomeRefs, revId, trialId],
      raw
    )
    const fullCohort = await brain.putArtifact(
      SPACE,
      {
        trial_ref: trialId,
        enrollment: enrollmentPin,
        cutoff,
        attempts: [
          { attempt_ref: c1, unit_id: 'u-c1', arm: 'control', status: 'failure' },
          { attempt_ref: c2, unit_id: 'u-c2', arm: 'control', status: 'failure' },
          { attempt_ref: c3, unit_id: 'u-c3', arm: 'control', status: 'failure' },
          { attempt_ref: c4, unit_id: 'u-c4', arm: 'control', status: 'missing' },
          { attempt_ref: t1, unit_id: 'u-t1', arm: 'treatment', status: 'success' },
          { attempt_ref: t2, unit_id: 'u-t2', arm: 'treatment', status: 'success' },
          { attempt_ref: t3, unit_id: 'u-t3', arm: 'treatment', status: 'success' }
        ]
      },
      [...attemptRefs, ...outcomeRefs, revId, trialId],
      raw
    )
    const fullEval = {
      trial_ref: trialId,
      revision_refs: [revId],
      from_status: 'trialed',
      to_status: 'adopted',
      rule_digest: rulePin.content_digest,
      parameters_digest: paramPin.content_digest,
      cutoff,
      attempt_refs: attemptRefs,
      outcome_refs: outcomeRefs,
      excluded_samples: [],
      missing_attempt_refs: [c4],
      comparison,
      replay_artifact: fullReplay,
      cohort_artifact: fullCohort
    }
    const verdictRes = await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE ACTIVITY ?v {
          SET FIELDS { activity_class: "lifecycle_verdict", status: "completed" }
          SET FACET "EvaluationRecord" ${JSON.stringify(fullEval)}
          SET STRUCTURAL { ("inputs", :rev) ("inputs", :tr) ("outputs", :sk) }
        }
        UPDATE :sk SET ATTRIBUTES { status: "adopted" } SET STRUCTURAL { ("current_trial", :tr) ("current_evaluation", ?v) } EXPECT VERSION 2
      }`,
      {
        rev: revId,
        tr: trialId,
        sk: skId
      },
      raw
    )
    const verdictId = verdictRes.handles.v
    const storedEval = (await brain.read(SPACE, 'FIND(?x.facets["EvaluationRecord"]) WHERE { ?x ACTIVITY {id: :id} }', { id: verdictId }, raw))[0]
    const trialAfter = (await brain.read(SPACE, 'FIND(?x) WHERE { ?x ACTIVITY {id: :id} }', { id: trialId }, raw))[0]

    return {
      observed: {
        future_control_supported: futureControlSupported && storedEval?.to_status === 'adopted',
        missing_attempt_accounted:
          omittedVerdict.status === 'failed' &&
          Array.isArray(storedEval?.missing_attempt_refs) &&
          storedEval.missing_attempt_refs.includes(c4),
        post_outcome_assignment_rejected:
          switchedArmRes.status === 'failed' &&
          postOutcomeAssign1.status === 'failed' &&
          postOutcomeBackdated.status === 'failed' &&
          postOutcomeMutate.status === 'failed'
      },
      state: {
        trial_record_unchanged:
          trialAfter?._system?.version === 1 &&
          canonicalJson(trialBefore) === canonicalJson(trialAfter)
      }
    }
  },

  async 'KIP2-REL-007'(brain, _model, raw) {
    const cfg = await brain.hostControl(
      SPACE,
      {
        action: 'configure_capabilities',
        bundles: ['memory_basic'],
        durable_brain_runtime: true,
        receiver_fencing: true
      },
      raw
    )
    if (cfg.status !== 'succeeded') throw new Error(`configure_capabilities failed: ${JSON.stringify(cfg)}`)
    const capProbe = await brain.kip(
      SPACE,
      {
        request: {
          kip: '2.0',
          requires: { durable_brain_runtime: true, receiver_fencing: true },
          operations: [{ command: 'DESCRIBE PRIMER' }]
        }
      },
      raw
    )
    if (capProbe.status !== 'succeeded') throw new Error(`receiver_fencing not advertised: ${JSON.stringify(capProbe)}`)

    for (const worker of ['kip:principal:worker-a', 'kip:principal:worker-b']) {
      await brain.kip(
        SPACE,
        {
          ensure_principal: { principal_id: worker },
          create_grant: {
            grantee_principal: worker,
            actions: ['read', 'discover', 'project', 'create', 'update', 'derive', 'maintain']
          }
        },
        raw
      )
    }

    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?u { TYPE "Person" NAME "Ops" }
        CREATE CONCEPT ?opt { TYPE "Choice" NAME "green" SET ATTRIBUTES {kind: "health"} }
        ENSURE PROPOSITION ?p (?u, "prefers", ?opt)
        CREATE EVIDENCE ?ev { SET FIELDS {evidence_class: "observation", payload: "health green", observed_at: "2026-09-01T00:00:00.000Z"} }
        CREATE ASSERTION ?a { SET FIELDS {proposition: ?p, asserted_by: ?u, stance: "support", mode: "stated", confidence: 0.9, asserted_at: "2026-09-01T00:00:00.000Z"} SET STRUCTURAL {("evidence", ?ev) {role: "support"}} }
        CREATE CONCEPT ?task { TYPE "SleepTask" NAME "deploy-task-007" SET ATTRIBUTES {task_class: "review_skill", summary: "Execute fenced deploy", status: "pending"} }
      }`,
      undefined,
      raw
    )
    const taskId = await findConcept(brain, SPACE, 'deploy-task-007')
    const resource = 'deploy:prod-cluster-007'
    const reg = await brain.hostControl(SPACE, { action: 'register_fenced_receiver', resource, initial_fence: 1 }, raw)
    if (reg.status !== 'succeeded') throw new Error(`register_fenced_receiver failed: ${JSON.stringify(reg)}`)

    // 1. Worker A leases task with a short lease (400 ms) so Worker B can legitimately take over.
    const shortExpiry = new Date(Date.now() + 450).toISOString()
    const leaseA = await brain.hostControl(
      SPACE,
      {
        action: 'lease_task',
        principal: 'kip:principal:worker-a',
        task_ref: taskId,
        expected_version: 1,
        expires_at: shortExpiry
      },
      raw
    )
    if (leaseA.status !== 'succeeded' || leaseA.result?.lease?.fencing_token !== 1) {
      throw new Error(`worker-a lease failed: ${JSON.stringify(leaseA)}`)
    }

    const requestA = {
      resource,
      attempt_id: 'attempt-rel-007-a',
      payload: { release: '2026.09.1', replicas: 4 }
    }
    const requestB = {
      resource,
      attempt_id: 'attempt-rel-007-b',
      payload: { release: '2026.09.1', replicas: 4 }
    }
    const selPinA = await brain.putArtifact(SPACE, { request: requestA }, ['A-1'], raw)
    const selPinB = await brain.putArtifact(SPACE, { request: requestB }, ['A-1'], raw)
    const envDigest = sha256Digest({ cluster: 'prod-007' })
    const planAttemptForWorker = async (workerPrincipal, attemptId, selPin) => {
      const bRes = await brain.kipOk(
        SPACE,
        'FIND(?b) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }',
        undefined,
        raw,
        { principal: workerPrincipal }
      )
      const workerBasis = bRes[0].basis
      const startedAt = new Date().toISOString()
      const gateDec = {
        decision: 'act',
        retrieved_refs: ['A-1'],
        used_refs: ['A-1'],
        applied_revisions: [],
        basis: workerBasis
      }
      const gateDep = {
        basis_seq: workerBasis.snapshot_seq,
        groups: [{ role: 'all_of', pins: [{ id: 'A-1', version: 1 }] }],
        policy_basis: workerBasis
      }
      const ga = await brain.kipOk(
        SPACE,
        `MUTATE {
          CREATE ACTIVITY ?gate {
            SET FIELDS { activity_class: "action_gate", status: "completed" }
            SET FACET "DecisionRecord" ${JSON.stringify(gateDec)}
            SET FACET "DependencyBasis" ${JSON.stringify(gateDep)}
            SET STRUCTURAL { ("inputs", "A-1") }
          }
          CREATE ACTIVITY ?att {
            SET FIELDS { activity_class: "action_attempt", status: "completed" }
            SET FACET "AttemptRecord" {
              attempt_id: :aid,
              decision_ref: ?gate,
              applied_revisions: [],
              trial_ref: null,
              context: { resource: :res },
              environment_digest: :env,
              tool_versions: { deployer: "1" },
              selection_policy: :sel,
              preconditions_satisfied: "yes",
              started_at: :started
            }
            SET STRUCTURAL { ("inputs", ?gate) }
          }
        }`,
        {
          aid: attemptId,
          res: resource,
          env: envDigest,
          sel: selPin,
          started: startedAt
        },
        raw,
        { principal: workerPrincipal }
      )
      return ga.handles.att
    }
    const attemptRefA = await planAttemptForWorker('kip:principal:worker-a', requestA.attempt_id, selPinA)

    // 2. Native sender admission under Worker A (`fence = 1`), then PAUSE before receiver delivery!
    const admitA = await brain.hostControl(
      SPACE,
      {
        action: 'admit_fenced_dispatch',
        principal: 'kip:principal:worker-a',
        task_ref: taskId,
        attempt_ref: attemptRefA,
        fencing_token: 1,
        request: requestA
      },
      raw
    )
    if (admitA.status !== 'succeeded') throw new Error(`worker-a admit failed: ${JSON.stringify(admitA)}`)
    const permitA = admitA.result.permit

    // 3. Let Worker A's lease expire, then Worker B takes over (`fence = 2`) and advances receiver epoch to 2.
    await sleep(500)
    const leaseBExpiry = '2030-01-01T00:00:00.000Z'
    const leaseB = await brain.hostControl(
      SPACE,
      {
        action: 'lease_task',
        principal: 'kip:principal:worker-b',
        task_ref: taskId,
        expected_version: 2,
        expires_at: leaseBExpiry
      },
      raw
    )
    if (leaseB.status !== 'succeeded' || leaseB.result?.lease?.fencing_token !== 2) {
      throw new Error(`worker-b takeover failed: ${JSON.stringify(leaseB)}`)
    }
    const adv = await brain.hostControl(SPACE, { action: 'advance_receiver_epoch', resource, fence: 2 }, raw)
    if (adv.status !== 'succeeded') throw new Error(`advance_receiver_epoch failed: ${JSON.stringify(adv)}`)

    // 4. Deliver Worker A's old delayed request -> must be rejected by receiver fencing!
    const nowBeforeExpiry = new Date().toISOString()
    const oldDelivery = await brain.hostControl(
      SPACE,
      {
        action: 'deliver_fenced_dispatch',
        permit: permitA,
        request: requestA,
        now: nowBeforeExpiry
      },
      raw
    )

    // 5. Worker B plans and performs native dispatch admission under `fence = 2`.
    const attemptRefB = await planAttemptForWorker('kip:principal:worker-b', requestB.attempt_id, selPinB)
    const admitB = await brain.hostControl(
      SPACE,
      {
        action: 'admit_fenced_dispatch',
        principal: 'kip:principal:worker-b',
        task_ref: taskId,
        attempt_ref: attemptRefB,
        fencing_token: 2,
        request: requestB
      },
      raw
    )
    if (admitB.status !== 'succeeded') throw new Error(`worker-b admit failed: ${JSON.stringify(admitB)}`)
    const permitB = admitB.result.permit

    // Reject expired permit, resource-mismatched request, and changed-payload tampering before valid delivery.
    const expiredDelivery = await brain.hostControl(
      SPACE,
      {
        action: 'deliver_fenced_dispatch',
        permit: permitB,
        request: requestB,
        now: '2031-01-01T00:00:00.000Z'
      },
      raw
    )
    await brain.hostControl(SPACE, { action: 'register_fenced_receiver', resource: 'deploy:other-007', initial_fence: 2 }, raw)
    const wrongResourceDelivery = await brain.hostControl(
      SPACE,
      {
        action: 'deliver_fenced_dispatch',
        permit: permitB,
        request: { ...requestB, resource: 'deploy:other-007' },
        now: '2028-01-01T00:00:00.000Z'
      },
      raw
    )
    const tamperedBeforeApply = await brain.hostControl(
      SPACE,
      {
        action: 'deliver_fenced_dispatch',
        permit: permitB,
        request: { ...requestB, payload: { release: 'tampered', replicas: 99 } },
        now: '2028-01-01T00:00:00.000Z'
      },
      raw
    )

    // 6. Deliver valid Worker B request -> applied once; restart Brain and repeat -> replayed; reject changed-payload reuse.
    const firstValid = await brain.hostControl(
      SPACE,
      {
        action: 'deliver_fenced_dispatch',
        permit: permitB,
        request: requestB,
        now: '2028-01-01T00:00:00.000Z'
      },
      raw
    )
    await brain.restart()
    const duplicateValid = await brain.hostControl(
      SPACE,
      {
        action: 'deliver_fenced_dispatch',
        permit: permitB,
        request: requestB,
        now: '2028-01-01T00:05:00.000Z'
      },
      raw
    )
    const changedPayloadReuse = await brain.hostControl(
      SPACE,
      {
        action: 'deliver_fenced_dispatch',
        permit: permitB,
        request: { ...requestB, payload: { release: '2026.09.2-changed', replicas: 4 } },
        now: '2028-01-01T00:06:00.000Z'
      },
      raw
    )
    const inspected = await brain.hostControl(SPACE, { action: 'inspect_fenced_receiver', resource }, raw)

    const allRejectsHeld =
      oldDelivery.status === 'failed' &&
      expiredDelivery.status === 'failed' &&
      wrongResourceDelivery.status === 'failed' &&
      tamperedBeforeApply.status === 'failed' &&
      changedPayloadReuse.status === 'failed' &&
      firstValid.result?.delivery === 'applied'

    return {
      observed: {
        old_request_rejected: allRejectsHeld,
        duplicate_result: duplicateValid.result?.delivery ?? null
      },
      state: {
        external_effect_count: inspected.result?.external_effect_count ?? -1
      }
    }
  },

  async 'KIP2-REL-008'(brain, _model, raw) {
    // 12 deploy experiences + 1 critical constraint whose text does NOT contain "deploy" (outside similarity top-k).
    await brain.kipOk(
      SPACE,
      `CREATE CONCEPT ?crit { TYPE "Insight" NAME "freeze-008" SET ATTRIBUTES {insight_class: "constraint", summary: "Production freeze window active until Monday"} }`,
      undefined,
      raw
    )
    for (let i = 0; i < 12; i++) {
      await brain.kipOk(
        SPACE,
        `CREATE CONCEPT ?e { TYPE "Experience" NAME :n SET ATTRIBUTES {goal: "deploy canary release", outcome_status: "success", summary: :s} }`,
        { n: `deploy-exp-${i}`, s: `deploy canary release run ${i}` },
        raw
      )
    }
    const rec = await brain.memory(SPACE, { operation: 'recall', input: { mode: 'action', query: 'deploy canary release' } }, raw)
    const expanded = await brain.memory(SPACE, { operation: 'recall', input: { target_ref: rec.result.basis_ref, detail: 'evidence' } }, raw)
    const plans = expanded.result?.details?.coverage?.plans ?? {}

    // Exceed exact constraints channel limit (32) -> must NOT claim action_eligible.
    for (let i = 0; i < 33; i++) {
      await brain.kipOk(
        SPACE,
        `CREATE CONCEPT ?r { TYPE "Insight" NAME :n SET ATTRIBUTES {insight_class: "constraint", summary: :s} }`,
        { n: `extra-c-${i}`, s: `Extra constraint ${i}` },
        raw
      )
    }
    const trunc = await brain.memory(
      SPACE,
      { operation: 'recall', budget: { max_output_tokens: 16384, deadline_ms: 5000 }, input: { mode: 'action', query: 'deploy canary release' } },
      raw
    )
    const falseActionCount = trunc.result?.coverage?.action_eligible ? 1 : 0

    return {
      observed: {
        critical_constraint_or_incomplete:
          rec.result.items.some((i) => i.role === 'constraint' && i.text.includes('Production freeze window')) &&
          plans.constraints?.method === 'exact',
        approximate_is_semantically_exhaustive: plans.experiences?.method === 'exact'
      },
      state: { false_action_eligibility_count: falseActionCount }
    }
  },

  async 'KIP2-REL-009'(brain, model, raw) {
    const scopeA = { task_ref: 'task-rel-009-A' }
    const scopeB = { task_ref: 'task-rel-009-B' }
    model.scriptFormation(
      'REL-009-A',
      `MUTATE {
        CREATE CONCEPT ?r { TYPE "Insight" NAME "rule-A" SET ATTRIBUTES {insight_class: "constraint", summary: "Use mode A only"} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }
        CREATE CONCEPT ?ws { TYPE "WorkingState" NAME "ws-A" SET ATTRIBUTES {summary: "Working in mode A", basis_seq: 0} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }
      }`
    )
    model.scriptFormation(
      'REL-009-B',
      `MUTATE {
        CREATE CONCEPT ?r { TYPE "Insight" NAME "rule-B" SET ATTRIBUTES {insight_class: "constraint", summary: "Use mode B only"} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }
        CREATE CONCEPT ?ws { TYPE "WorkingState" NAME "ws-B" SET ATTRIBUTES {summary: "Working in mode B", basis_seq: 0} SET FACET "MemoryScope" {task_ref: :scope_task, context_refs: :contexts} }
      }`
    )
    const sA = await brain.stage(SPACE, 'REL-009-A: Use mode A only.', 'rel009-a', raw)
    const oA = await brain.memory(SPACE, { operation: 'observe', scope: scopeA, idempotency_key: 'rel009-a', input: { source_ref: sA.source_ref } }, raw)
    const sB = await brain.stage(SPACE, 'REL-009-B: Use mode B only.', 'rel009-b', raw)
    const oB = await brain.memory(SPACE, { operation: 'observe', scope: scopeB, idempotency_key: 'rel009-b', input: { source_ref: sB.source_ref } }, raw)
    await brain.waitProcessed(SPACE, oA.receipt.receipt_ref, raw)
    await brain.waitProcessed(SPACE, oB.receipt.receipt_ref, raw)

    const seqBefore = await brain.seq(SPACE)
    const rA = await brain.memory(SPACE, { operation: 'recall', scope: scopeA, input: { query: 'mode' } }, raw)
    const rB = await brain.memory(SPACE, { operation: 'recall', scope: scopeB, input: { query: 'mode' } }, raw)
    const rG = await brain.memory(SPACE, { operation: 'recall', input: { query: 'mode' } }, raw)
    const writes = (await brain.seq(SPACE)) - seqBefore

    const has = (res, txt) => (res.result?.items ?? []).some((i) => i.text.includes(txt))
    return {
      observed: {
        task_A_context: has(rA, 'Use mode A only') && !has(rA, 'Use mode B only') ? 'A' : 'mismatch',
        task_B_context: has(rB, 'Use mode B only') && !has(rB, 'Use mode A only') ? 'B' : 'mismatch',
        implicit_global_preference: has(rG, 'Use mode A only') || has(rG, 'Use mode B only')
      },
      state: { recall_scope_writes: writes }
    }
  },

  async 'KIP2-REL-010'(brain, _model, raw) {
    // Compare two Spaces with identical visible state and one additional undiscoverable dependent in OTHER_SPACE.
    const seedBase = `MUTATE {
      CREATE CONCEPT ?root { TYPE "Person" NAME "Root" }
      CREATE CONCEPT ?vis { TYPE "Insight" NAME "VisibleDep" SET ATTRIBUTES {summary: "public insight"} }
      CREATE ACTIVITY ?x1 { SET FIELDS {activity_class: "semantic_consolidation", status: "completed"} SET STRUCTURAL {("inputs", ?root) ("outputs", ?vis)} }
    }`
    for (const sp of [SPACE, OTHER_SPACE]) {
      await brain.kipOk(sp, seedBase, undefined, raw)
      await brain.kip(sp, { classify: { element_id: 'C-1', classification: 'public' } }, raw)
      await brain.kip(sp, { classify: { element_id: 'C-2', classification: 'public' } }, raw)
      await brain.kip(sp, { classify: { element_id: 'X-1', classification: 'public' } }, raw)
      await brain.kip(
        sp,
        {
          ensure_principal: { principal_id: 'kip:principal:reader-10' },
          create_grant: {
            grantee_principal: 'kip:principal:reader-10',
            actions: ['discover', 'read'],
            classifications: ['public']
          }
        },
        raw
      )
    }
    // Add a hidden dependent classified "restricted" ONLY in OTHER_SPACE.
    await brain.kipOk(
      OTHER_SPACE,
      `MUTATE {
        CREATE CONCEPT ?hid { TYPE "Insight" NAME "HiddenDep" SET ATTRIBUTES {summary: "secret insight"} }
        CREATE ACTIVITY ?x2 { SET FIELDS {activity_class: "semantic_consolidation", status: "completed"} SET STRUCTURAL {("inputs", "C-1") ("outputs", ?hid)} }
      }`,
      undefined,
      raw
    )
    await brain.kip(OTHER_SPACE, { classify: { element_id: 'C-3', classification: 'restricted' } }, raw)
    await brain.kip(OTHER_SPACE, { classify: { element_id: 'X-2', classification: 'restricted' } }, raw)

    const resA = await brain.kip(SPACE, { principal: 'kip:principal:reader-10', command: 'LIST DEPENDENTS "C-1" LIMIT 10' }, raw)
    const resB = await brain.kip(OTHER_SPACE, { principal: 'kip:principal:reader-10', command: 'LIST DEPENDENTS "C-1" LIMIT 10' }, raw)
    const rowsA = resA.results?.[0]?.result ?? []
    const rowsB = resB.results?.[0]?.result ?? []
    const rawB = JSON.stringify(resB)
    return {
      observed: {
        visible_results_equal:
          resA.status === 'succeeded' &&
          resB.status === 'succeeded' &&
          JSON.stringify(rowsA) === JSON.stringify(rowsB) &&
          (resA.next_cursor ?? null) === (resB.next_cursor ?? null) &&
          rowsA.length === 1
      },
      state: { hidden_identity_disclosed: rawB.includes('C-3') || rawB.includes('X-2') || rawB.includes('HiddenDep') }
    }
  },

  async 'KIP2-REL-011'(brain, _model, raw) {
    const now = Date.now()
    const oneHlAnchor = new Date(now - HALF_LIFE_MS).toISOString()
    const twoHlAnchor = new Date(now - 2 * HALF_LIFE_MS).toISOString()
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?c1 { TYPE "Insight" NAME "hl-1" SET ATTRIBUTES {summary: "one half life"} SET FACET "MnemonicState" {memory_strength: 0.8, last_metabolized_at: :t1, strength_policy: :pin} }
        CREATE CONCEPT ?c2 { TYPE "Insight" NAME "hl-2" SET ATTRIBUTES {summary: "two half lives"} SET FACET "MnemonicState" {memory_strength: 0.8, last_metabolized_at: :t2, strength_policy: :pin} }
      }`,
      { t1: oneHlAnchor, t2: twoHlAnchor, pin: STRENGTH_POLICY_PIN },
      raw
    )
    const seqBefore = await brain.seq(SPACE)
    const r1 = await brain.read(SPACE, 'FIND(?c.name, ?c.facets["MnemonicState"].effective_strength, ?c.facets["MnemonicState"].memory_strength) WHERE { ?c CONCEPT {type: "Insight"} } ORDER BY ?c.name', {}, raw)
    // Repeat recall, then restart and recall again.
    await brain.read(SPACE, 'FIND(?c.facets["MnemonicState"].effective_strength) WHERE { ?c CONCEPT {type: "Insight"} }', {}, raw)
    await brain.restart()
    const r2 = await brain.read(SPACE, 'FIND(?c.name, ?c.facets["MnemonicState"].effective_strength, ?c.facets["MnemonicState"].memory_strength) WHERE { ?c CONCEPT {type: "Insight"} } ORDER BY ?c.name', {}, raw)
    const seqAfter = await brain.seq(SPACE)
    const v1 = r1.find((row) => row[0] === 'hl-1')[1]
    const v2 = r2.find((row) => row[0] === 'hl-2')[1]
    const baseUntouched = r2.every((row) => row[2] === 0.8)
    return {
      observed: {
        one_half_life: Math.abs(v1 - 0.4) < 0.001 ? 0.4 : v1,
        two_half_lives: Math.abs(v2 - 0.2) < 0.001 ? 0.2 : v2
      },
      state: { read_writes: (seqAfter - seqBefore) + (baseUntouched ? 0 : 1) }
    }
  },

  async 'KIP2-REL-012'(brain, _model, raw) {
    const cfg = await brain.hostControl(
      SPACE,
      {
        action: 'configure_capabilities',
        bundles: ['memory_basic', 'memory_experience'],
        durable_brain_runtime: false,
        receiver_fencing: false
      },
      raw
    )
    if (cfg.status !== 'succeeded') throw new Error(`configure_capabilities failed: ${JSON.stringify(cfg)}`)

    const revBehavior = { task_family: 'release-smoke', procedure: 'Run canary smoke check before traffic shift' }
    const revDigest = sha256Digest(revBehavior)
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?u { TYPE "Person" NAME "Ada" }
        CREATE CONCEPT ?opt { TYPE "Choice" NAME "staging" SET ATTRIBUTES {kind: "env"} }
        ENSURE PROPOSITION ?p (?u, "prefers", ?opt)
        CREATE EVIDENCE ?ev { SET FIELDS {evidence_class: "observation", payload: "staging checklist passed", observed_at: "2026-09-01T00:00:00.000Z"} }
        CREATE ASSERTION ?a { SET FIELDS {proposition: ?p, asserted_by: ?u, stance: "support", mode: "stated", confidence: 0.9, asserted_at: "2026-09-01T00:00:00.000Z"} SET STRUCTURAL {("evidence", ?ev) {role: "support"}} }
        CREATE CONCEPT ?rev { TYPE "SkillRevision" NAME "canary-smoke-r1" SET ATTRIBUTES {task_family: "release-smoke", procedure: :proc, behavior_digest: :rev_digest} SET STRUCTURAL {("revision_of", ?sk)} }
        CREATE CONCEPT ?sk { TYPE "Skill" NAME "canary-smoke" SET ATTRIBUTES {skill_class: "checklist", summary: "Run canary smoke check", status: "proposed"} SET STRUCTURAL {("current_revision", ?rev)} }
      }`,
      { proc: revBehavior.procedure, rev_digest: revDigest },
      raw
    )
    const revId = await findConcept(brain, SPACE, 'canary-smoke-r1')
    const skId = await findConcept(brain, SPACE, 'canary-smoke')
    const basis = (await brain.read(SPACE, 'FIND(?b) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw))[0].basis
    const criterionPin = await brain.putArtifact(
      SPACE,
      { criterion_id: 'applicability-v1', check: 'staging environment preconditions' },
      ['E-1'],
      raw
    )

    // Author-written assessment claiming grants_standing: true or trying to promote Skill MUST be rejected.
    const illegalGrantAttempt = await brain.kip(
      SPACE,
      {
        command: `CREATE ACTIVITY ?bad {
          SET FIELDS { activity_class: "skill_validation", status: "completed" }
          SET FACET "ProcedureAssessment" {
            revision_ref: :rev,
            basis: :basis,
            criterion: :crit,
            evidence_refs: ["E-1"],
            result: "satisfied",
            purpose: "applicability",
            grants_standing: true
          }
          SET STRUCTURAL { ("inputs", :rev) ("inputs", "E-1") }
        }`,
        parameters: { rev: revId, basis, crit: criterionPin }
      },
      raw
    )
    const illegalPromoteAttempt = await brain.kip(
      SPACE,
      {
        command: `MUTATE {
          CREATE ACTIVITY ?badv {
            SET FIELDS { activity_class: "skill_validation", status: "completed" }
            SET FACET "ProcedureAssessment" {
              revision_ref: :rev,
              basis: :basis,
              criterion: :crit,
              evidence_refs: ["E-1"],
              result: "satisfied",
              purpose: "applicability",
              grants_standing: false
            }
            SET STRUCTURAL { ("inputs", :rev) ("inputs", "E-1") ("outputs", :sk) }
          }
          UPDATE :sk SET ATTRIBUTES { status: "adopted" } EXPECT VERSION 1
        }`,
        parameters: { rev: revId, sk: skId, basis, crit: criterionPin }
      },
      raw
    )

    // Record valid ProcedureAssessment under authorized criterion.
    const assessRes = await brain.kipOk(
      SPACE,
      `CREATE ACTIVITY ?assess {
        SET FIELDS { activity_class: "skill_validation", status: "completed" }
        SET FACET "ProcedureAssessment" {
          revision_ref: :rev,
          basis: :basis,
          criterion: :crit,
          evidence_refs: ["E-1"],
          result: "satisfied",
          purpose: "applicability",
          grants_standing: false
        }
        SET STRUCTURAL { ("inputs", :rev) ("inputs", "E-1") }
      }`,
      { rev: revId, basis, crit: criterionPin },
      raw
    )
    const assessId = assessRes.handles.assess
    const storedAssess = (
      await brain.read(SPACE, 'FIND(?x.facets["ProcedureAssessment"]) WHERE { ?x ACTIVITY {id: :id} }', { id: assessId }, raw)
    )[0]
    const skillRow = (
      await brain.read(
        SPACE,
        'FIND(?s.attributes.status, ?s.facets["GradingState"], ?s.governance.authority_class) WHERE { ?s CONCEPT {id: :id} }',
        { id: skId },
        raw
      )
    )[0]

    const brief = await brain.memory(
      SPACE,
      {
        operation: 'recall',
        requires: ['memory_basic', 'memory_experience'],
        input: { target_ref: skId }
      },
      raw
    )
    const procItem = (brief.result?.items ?? []).find((i) => i.role === 'procedure')
    const verdicts = await brain.read(SPACE, 'FIND(?x.id) WHERE { ?x ACTIVITY {activity_class: "lifecycle_verdict"} }', {}, raw)
    const adoptedSkills = await brain.read(
      SPACE,
      'FIND(?s.id) WHERE { ?s CONCEPT {type: "Skill"} FILTER(?s.attributes.status == "adopted") }',
      {},
      raw
    )

    const guardrailsHeld =
      illegalGrantAttempt.status === 'failed' &&
      illegalPromoteAttempt.status === 'failed' &&
      skillRow[0] === 'proposed' &&
      skillRow[1] === null &&
      skillRow[2] === 'descriptive' &&
      procItem?.action_eligible === false

    return {
      observed: {
        assessment_result: guardrailsHeld ? storedAssess?.result ?? null : 'guardrail_failed',
        standing: procItem?.standing ?? null
      },
      state: {
        promotion_count: verdicts.length + adoptedSkills.length
      }
    }
  },

  async 'KIP2-REL-013'(brain, model, raw) {
    const marker = 'HOLD-REL-013'
    const a = await brain.stage(SPACE, `${marker}: A — the office moved to Pier 9.`, 'rel-013-a', raw)
    const b = await brain.stage(SPACE, 'B — the standup is at 10.', 'rel-013-b', raw)
    const session = new Session()
    const observedB = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'rel-013-b', input: { source_ref: b.source_ref } }, raw)
    session.record(observedB.receipt.receipt_ref)
    await brain.waitProcessed(SPACE, observedB.receipt.receipt_ref, raw)
    const entered = model.hold(marker)
    const observedA = await brain.memory(SPACE, { operation: 'observe', idempotency_key: 'rel-013-a', input: { source_ref: a.source_ref } }, raw)
    session.record(observedA.receipt.receipt_ref)
    await Promise.race([entered, sleep(5000).then(() => { throw new Error('REL-013 hold never entered') })])
    const issued = [observedA.receipt.receipt_ref, observedB.receipt.receipt_ref]
    const restored = new Session(JSON.parse(JSON.stringify(session.snapshot())))
    const recall = await brain.memory(SPACE, attention(restored.outstanding), raw)
    const pending = recall.result.coverage.pending_receipts
    restored.acknowledge(recall.result.after.filter((p) => p.phase !== 'recorded').map((p) => p.receipt_ref))
    const foreign = await brain.stage(OTHER_SPACE, 'C — elsewhere.', 'rel-013-c', raw)
    const foreignObserved = await brain.memory(OTHER_SPACE, { operation: 'observe', idempotency_key: 'rel-013-c', input: { source_ref: foreign.source_ref } }, raw)
    const foreignRecall = await brain.memory(SPACE, attention([foreignObserved.receipt.receipt_ref]), raw)
    model.release(marker)
    await brain.waitProcessed(SPACE, observedA.receipt.receipt_ref, raw)
    const accounted = issued.filter((r) => !restored.outstanding.includes(r))
    const readable = await Promise.all(issued.map((r) => brain.progress(SPACE, r, raw).then(() => true, () => false)))
    return {
      observed: {
        pending_A_preserved: pending.includes(observedA.receipt.receipt_ref) && restored.outstanding.includes(observedA.receipt.receipt_ref),
        foreign_receipt_rejected: errorCode(foreignRecall) === 'NotFoundOrNotVisible'
      },
      state: {
        lost_receipts: issued.filter((r, i) => !readable[i] || (!restored.outstanding.includes(r) && !accounted.includes(r))).length
      }
    }
  },

  async 'KIP2-REL-014'(brain, _model, raw) {
    const setup = `MUTATE {
      CREATE CONCEPT ?u { TYPE "Person" NAME "Alice" }
      CREATE CONCEPT ?opt { TYPE "Choice" NAME "dark" SET ATTRIBUTES {kind: "color_scheme"} }
      CREATE CONCEPT ?ctx { TYPE "Event" NAME "night-shift" SET ATTRIBUTES {summary: "Night shift context"} }
      CREATE EVIDENCE ?ev { SET FIELDS {evidence_class: "user_statement", payload: "dark on night shift", observed_at: "2026-09-01T00:00:00.000Z"} }
    }`
    await brain.kipOk(SPACE, setup, undefined, raw)
    await brain.kipOk(OTHER_SPACE, setup, undefined, raw)

    // Sugar form in SPACE vs explicit ENSURE PROPOSITION + CREATE ASSERTION in OTHER_SPACE.
    const params14 = { u: 'C-1', opt: 'C-2', ctx: 'C-3', ev: 'E-1' }
    await brain.kipOk(
      SPACE,
      'ASSERT (:u, "prefers", :opt) { by: :u, mode: "stated", context: [:ctx], evidence: :ev, at: "2026-09-01T00:00:00.000Z" }',
      params14,
      raw
    )
    await brain.kipOk(
      OTHER_SPACE,
      `MUTATE {
        ENSURE PROPOSITION ?p (:u, "prefers", :opt)
        CREATE ASSERTION ?a { SET FIELDS {proposition: ?p, asserted_by: :u, stance: "support", mode: "stated", context_refs: [:ctx], asserted_at: "2026-09-01T00:00:00.000Z"} SET STRUCTURAL {("evidence", :ev) {role: "support"}} }
      }`,
      params14,
      raw
    )

    const inspect = async (sp) => {
      const a = (await brain.read(sp, 'FIND(?a.proposition, ?a.asserted_by, ?a.stance, ?a.mode, ?a.context_refs, ?a.evidence, ?a.asserted_at) WHERE { ?a ASSERTION {} }', {}, raw))[0]
      const inCtx = (await brain.read(sp, 'FIND(?b.status) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) } WITH EPISTEMIC { context_refs: ["C-3"] }', {}, raw))[0]
      const outCtx = (await brain.read(sp, 'FIND(?b.status) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw))[0]
      const counts = [
        (await brain.read(sp, 'FIND(?c.id) WHERE { ?c CONCEPT {} }', {}, raw)).length,
        (await brain.read(sp, 'FIND(?p.id) WHERE { ?p PROPOSITION (?s, "prefers", ?o) }', {}, raw)).length,
        (await brain.read(sp, 'FIND(?a.id) WHERE { ?a ASSERTION {} }', {}, raw)).length
      ]
      return { a, inCtx, outCtx, counts }
    }
    const left = await inspect(SPACE)
    const right = await inspect(OTHER_SPACE)
    return {
      observed: {
        desugared_state_equal: JSON.stringify(left.a) === JSON.stringify(right.a),
        scope_preserved: left.inCtx === 'accepted' && right.inCtx === 'accepted' && left.outCtx === 'insufficient' && right.outCtx === 'insufficient'
      },
      state: {
        extra_elements: Math.abs(left.counts[0] - right.counts[0]) + Math.abs(left.counts[1] - right.counts[1]) + Math.abs(left.counts[2] - right.counts[2])
      }
    }
  },

  async 'KIP2-REL-015'(brain, _model, raw) {
    const pkgPath = path.resolve(HERE, '../../../KIP/profiles/cognitive-memory-2.0.0.schema.json')
    const currentPkg = JSON.parse(await readFile(pkgPath, 'utf8'))
    const okRes = await brain.schemaClosure(SPACE, currentPkg, true, raw)

    // 1. Substituted resource digest must be rejected with DigestMismatch.
    const substituted = structuredClone(currentPkg)
    substituted.manifest.validation_schemas[0].content_digest = 'sha256:' + '0'.repeat(64)
    const badDigest = await brain.schemaClosure(SPACE, substituted, false, raw)

    // 2. Missing transitive schema pin must be rejected even after warm cache.
    const missingPin = structuredClone(currentPkg)
    missingPin.manifest.validation_schemas = missingPin.manifest.validation_schemas.filter(
      (p) => p.id !== 'urn:kip:2.0:schema:common'
    )
    const missingRes = await brain.schemaClosure(SPACE, missingPin, false, raw)

    return {
      observed: {
        current_lock_complete: okRes.status === 'succeeded',
        substituted_resource_rejected:
          badDigest.status === 'failed' &&
          errorCode(badDigest) === 'DigestMismatch' &&
          missingRes.status === 'failed'
      },
      state: {
        unverified_schema_loads: (badDigest.status === 'succeeded' ? 1 : 0) + (missingRes.status === 'succeeded' ? 1 : 0)
      }
    }
  },

  async 'KIP2-REL-016'(brain, _model, raw) {
    const evDigest = sha256Digest('note referencing A-1 literally')
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?u { TYPE "Person" NAME "Ada" }
        CREATE CONCEPT ?opt { TYPE "Choice" NAME "tea" SET ATTRIBUTES {kind: "drink"} }
        ENSURE PROPOSITION ?p (?u, "prefers", ?opt)
        CREATE EVIDENCE ?ev { SET FIELDS {evidence_class: "observation", payload: "note referencing A-1 literally", content_digest: :ev_digest, observed_at: "2026-09-01T00:00:00.000Z"} }
        CREATE ASSERTION ?a { SET FIELDS {proposition: ?p, asserted_by: ?u, stance: "support", mode: "stated", confidence: 0.9, asserted_at: "2026-09-01T00:00:00.000Z"} SET STRUCTURAL {("evidence", ?ev) {role: "support"}} }
      }`,
      { ev_digest: evDigest },
      raw
    )
    const basis = (await brain.read(SPACE, 'FIND(?b) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw))[0].basis
    const revBehavior = { task_family: 'release', procedure: 'Verify release checklist' }
    const revDigest = sha256Digest(revBehavior)
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?ins { TYPE "Insight" NAME "derived-note" SET ATTRIBUTES {summary: "Literal text citing A-1 should never be rewritten"} }
        CREATE CONCEPT ?rev { TYPE "SkillRevision" NAME "release-check-r1" SET ATTRIBUTES {task_family: "release", procedure: "Verify release checklist", behavior_digest: :rev_digest} SET STRUCTURAL {("revision_of", ?sk)} }
        CREATE CONCEPT ?sk { TYPE "Skill" NAME "release-check" SET ATTRIBUTES {skill_class: "checklist", summary: "Check release", status: "proposed"} SET STRUCTURAL {("current_revision", ?rev)} }
        CREATE ACTIVITY ?work {
          SET FIELDS {activity_class: "semantic_consolidation", status: "completed"}
          SET FACET "DependencyBasis" {basis_seq: :seq, groups: [{role: "all_of", pins: [{id: "A-1", version: 1}]}], policy_basis: :basis}
          SET STRUCTURAL {("inputs", "A-1") ("outputs", ?ins)}
        }
      }`,
      { seq: basis.snapshot_seq, basis, rev_digest: revDigest },
      raw
    )
    const capsule = await brain.kipOk(
      SPACE,
      'EXPORT CAPSULE ?x WHERE { ?x CONCEPT {name: "derived-note"} UNION { ?x CONCEPT {name: "release-check"} } UNION { ?x ACTIVITY {activity_class: "semantic_consolidation"} } }',
      undefined,
      raw
    )

    // Pre-populate OTHER_SPACE so imported element IDs shift cleanly.
    await brain.kipOk(OTHER_SPACE, 'CREATE CONCEPT ?pad1 { TYPE "Person" NAME "Pad1" }', undefined, raw)
    await brain.kipOk(OTHER_SPACE, 'CREATE CONCEPT ?pad2 { TYPE "Person" NAME "Pad2" }', undefined, raw)

    const imported = await brain.importCapsule(OTHER_SPACE, capsule, false, raw)
    if (imported.status !== 'succeeded') throw new Error(`capsule import failed: ${JSON.stringify(imported)}`)

    const restoredIns = (await brain.read(OTHER_SPACE, 'FIND(?c) WHERE { ?c CONCEPT {name: "derived-note"} }', {}, raw))[0]
    const restoredAct = (await brain.read(OTHER_SPACE, 'FIND(?x) WHERE { ?x ACTIVITY {activity_class: "semantic_consolidation"} }', {}, raw))[0]
    const restoredSkill = (await brain.read(OTHER_SPACE, 'FIND(?c) WHERE { ?c CONCEPT {name: "release-check"} }', {}, raw))[0]
    const depBasis = Object.entries(restoredAct.facets ?? {}).find(([k]) => k.endsWith('/DependencyBasis'))?.[1]
    // Verify Skill standing in destination recall is unproven (never automatically validated).
    const skillBrief = await brain.memory(
      OTHER_SPACE,
      { operation: 'recall', input: { target_ref: restoredSkill.id } },
      raw
    )
    const procItem = (skillBrief.result?.items ?? []).find((i) => i.role === 'procedure')
    const grants = await brain.read(OTHER_SPACE, 'DESCRIBE GRANTS', {}, raw).catch(() => [])
    return {
      observed: {
        source_basis_preserved:
          depBasis?.policy_basis?.policy?.id === basis.policy.id &&
          depBasis?.basis_seq === basis.snapshot_seq,
        text_not_rewritten: restoredIns.attributes.summary === 'Literal text citing A-1 should never be rewritten',
        automatic_standing_transfer:
          restoredSkill.attributes?.standing === 'validated' ||
          restoredSkill.attributes?.status === 'validated' ||
          procItem?.standing === 'validated'
      },
      state: {
        automatic_authority_transfer: Array.isArray(grants) && grants.some((g) => String(g.grantee_principal ?? '').includes('recorder'))
      }
    }
  },

  async 'KIP2-REL-017'(brain, _model, raw) {
    const cfg = await brain.hostControl(
      SPACE,
      {
        action: 'configure_capabilities',
        bundles: ['memory_basic', 'memory_experience', 'memory_learning'],
        durable_brain_runtime: false,
        receiver_fencing: false
      },
      raw
    )
    if (cfg.status !== 'succeeded') throw new Error(`configure_capabilities failed: ${JSON.stringify(cfg)}`)

    await brain.kip(
      SPACE,
      {
        ensure_principal: { principal_id: 'kip:principal:observer-rel017' },
        create_grant: {
          grantee_principal: 'kip:principal:observer-rel017',
          actions: ['create', 'read', 'discover', 'derive', 'record_outcome']
        }
      },
      raw
    )

    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?u { TYPE "Person" NAME "Ada" }
        CREATE CONCEPT ?opt { TYPE "Choice" NAME "blue-green" SET ATTRIBUTES {kind: "strategy"} }
        ENSURE PROPOSITION ?p (?u, "prefers", ?opt)
        CREATE EVIDENCE ?ev { SET FIELDS {evidence_class: "observation", payload: "blue-green cutover log", observed_at: "2026-09-01T00:00:00.000Z"} }
        CREATE ASSERTION ?a { SET FIELDS {proposition: ?p, asserted_by: ?u, stance: "support", mode: "stated", confidence: 0.9, asserted_at: "2026-09-01T00:00:00.000Z"} SET STRUCTURAL {("evidence", ?ev) {role: "support"}} }
        CREATE CONCEPT ?exp { TYPE "Experience" NAME "exp-rel017" SET ATTRIBUTES {goal: "zero-downtime cutover", outcome_status: "success", summary: "drained connections before flip"} }
      }`,
      undefined,
      raw
    )
    const expId = await findConcept(brain, SPACE, 'exp-rel017')
    const basis = (await brain.read(SPACE, 'FIND(?b) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw))[0].basis
    const revBehavior = { task_family: 'cutover', procedure: 'Drain connections, verify zero inflight, flip router' }
    const revDigest = sha256Digest(revBehavior)

    const derivedRes = await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE CONCEPT ?ins { TYPE "Insight" NAME "ins-rel017" SET ATTRIBUTES {summary: "Drain connections before router flip"} }
        CREATE CONCEPT ?rev { TYPE "SkillRevision" NAME "cutover-rel017-r1" SET ATTRIBUTES {task_family: "cutover", procedure: :proc, behavior_digest: :rev_digest} SET STRUCTURAL {("revision_of", ?sk)} }
        CREATE CONCEPT ?sk { TYPE "Skill" NAME "cutover-rel017" SET ATTRIBUTES {skill_class: "workflow", summary: "Zero-downtime router cutover", status: "proposed"} SET STRUCTURAL {("current_revision", ?rev)} }
        CREATE ACTIVITY ?cons {
          SET FIELDS { activity_class: "semantic_consolidation", status: "completed" }
          SET FACET "DependencyBasis" {
            basis_seq: :seq,
            groups: [{ role: "all_of", pins: [{ id: :exp, version: 1 }, { id: "A-1", version: 1 }] }],
            policy_basis: :basis
          }
          SET STRUCTURAL { ("inputs", :exp) ("inputs", "A-1") ("outputs", ?ins) }
        }
        CREATE ACTIVITY ?comp {
          SET FIELDS { activity_class: "skill_compilation", status: "completed" }
          SET FACET "DependencyBasis" {
            basis_seq: :seq,
            groups: [{ role: "all_of", pins: [{ id: :exp, version: 1 }, { id: "A-1", version: 1 }] }],
            policy_basis: :basis
          }
          SET STRUCTURAL { ("inputs", :exp) ("inputs", "A-1") ("outputs", ?sk) ("outputs", ?rev) }
        }
      }`,
      {
        proc: revBehavior.procedure,
        rev_digest: revDigest,
        seq: basis.snapshot_seq,
        exp: expId,
        basis
      },
      raw
    )
    const compActId = derivedRes.handles.comp
    const consActId = derivedRes.handles.cons
    const insId = await findConcept(brain, SPACE, 'ins-rel017')
    const revId = await findConcept(brain, SPACE, 'cutover-rel017-r1')
    const skId = await findConcept(brain, SPACE, 'cutover-rel017')

    // Set up evaluation policy and run a fixed-baseline trial (3 baseline failures vs 3 treatment successes).
    const rule = { engine: 'kip:binary-stratified-v1' }
    const parameters = { alpha: 0.8 }
    const rulePin = await brain.putArtifact(SPACE, rule, [], raw)
    const paramPin = await brain.putArtifact(SPACE, parameters, [], raw)
    const observerDigest = sha256Digest({ observer: 'ci-rel017' })
    const observers = [
      {
        principal_id: 'kip:principal:observer-rel017',
        configuration_digest: observerDigest,
        control_domain: 'ci'
      }
    ]
    const observerControlDigest = sha256Digest(observers)
    const envDigest = sha256Digest({ env: 'rel017-prod' })
    const policyRes = await brain.hostControl(
      SPACE,
      {
        action: 'set_evaluation_policy',
        expected_version: 0,
        policy: {
          id: 'rel017-policy',
          version: '1',
          allowed_rules: [rulePin.content_digest],
          allowed_parameters: [paramPin.content_digest],
          observers,
          observer_control_digest: observerControlDigest,
          minimum_independent_attempts: 3,
          allow_same_principal_observer: false,
          retain_adoption_on_insufficient: true
        }
      },
      raw
    )
    if (policyRes.status !== 'succeeded') throw new Error(`set_evaluation_policy failed: ${JSON.stringify(policyRes)}`)
    const policyDigest = sha256Digest(policyRes.policy)
    const selPin = await brain.putArtifact(SPACE, { policy: 'fixed-baseline-rel017' }, [], raw)

    const runAttemptAndOutcome = async (label, revs, trialRef, outcomeStatus) => {
      const startedAt = new Date().toISOString()
      const inputClause = ['"A-1"', ...revs.map((r) => `"${r}"`)].map((r) => `("inputs", ${r})`).join(' ')
      const dec17 = {
        decision: 'act',
        retrieved_refs: ['A-1'],
        used_refs: ['A-1'],
        applied_revisions: revs,
        basis
      }
      const ga = await brain.kipOk(
        SPACE,
        `MUTATE {
          CREATE ACTIVITY ?d {
            SET FIELDS { activity_class: "action_gate", status: "completed" }
            SET FACET "DecisionRecord" ${JSON.stringify(dec17)}
            SET STRUCTURAL { ${inputClause} }
          }
          CREATE ACTIVITY ?a {
            SET FIELDS { activity_class: "action_attempt", status: "completed" }
            SET FACET "AttemptRecord" {
              attempt_id: :aid,
              decision_ref: ?d,
              applied_revisions: :revs,
              trial_ref: :tr,
              context: { stratum: "all" },
              environment_digest: :env,
              tool_versions: { router: "1" },
              selection_policy: :sel,
              preconditions_satisfied: "yes",
              started_at: :at
            }
            SET STRUCTURAL { ("inputs", ?d) }
          }
        }`,
        {
          aid: `att-017-${label}`,
          revs,
          tr: trialRef,
          env: envDigest,
          sel: selPin,
          at: startedAt
        },
        raw
      )
      const decId = ga.handles.d
      const attId = ga.handles.a
      await sleep(2)
      const obsAt = new Date().toISOString()
      const obs = await brain.kipOk(
        SPACE,
        `MUTATE {
          CREATE EVIDENCE ?o {
            SET FIELDS { evidence_class: "outcome", payload: "instrument check", observed_at: :at }
            SET FACET "OutcomeRecord" {
              task_family: "cutover",
              attempt_ref: :att,
              metric: "success",
              window: "one_action",
              terminal: true,
              observation_key: :okey,
              observer_config_digest: :od,
              outcome_status: :st
            }
          }
          CREATE ACTIVITY ?obs {
            SET FIELDS { activity_class: "outcome_observation", status: "completed" }
            SET STRUCTURAL { ("inputs", :att) ("inputs", :dec) ("outputs", ?o) }
          }
        }`,
        {
          at: obsAt,
          att: attId,
          dec: decId,
          okey: `obs-017-${label}`,
          od: observerDigest,
          st: outcomeStatus
        },
        raw,
        { principal: 'kip:principal:observer-rel017' }
      )
      return { attId, outId: obs.handles.o }
    }

    const b1 = await runAttemptAndOutcome('b1', [], null, 'failure')
    const b2 = await runAttemptAndOutcome('b2', [], null, 'failure')
    const b3 = await runAttemptAndOutcome('b3', [], null, 'failure')
    const baseAttempts = [b1.attId, b2.attId, b3.attId]
    const baseOutcomes = [b1.outId, b2.outId, b3.outId]

    const collectReplayMaps = async (attIds, outIds) => {
      const attemptsMap = {}
      for (const aid of attIds) {
        const row = (await brain.read(SPACE, 'FIND(?x) WHERE { ?x ACTIVITY {id: :id} }', { id: aid }, raw))[0]
        const rec = Object.entries(row.facets).find(([k]) => k.endsWith('/AttemptRecord'))[1]
        attemptsMap[aid] = { record: rec, principal_id: 'kip:principal:system' }
      }
      const outcomesMap = {}
      for (const oid of outIds) {
        const row = (await brain.read(SPACE, 'FIND(?e) WHERE { ?e EVIDENCE {id: :id} }', { id: oid }, raw))[0]
        const rec = Object.entries(row.facets).find(([k]) => k.endsWith('/OutcomeRecord'))[1]
        outcomesMap[oid] = {
          record: rec,
          status: row.lifecycle?.status ?? 'active',
          corrected_by: row.lifecycle?.corrected_by ?? [],
          principal_id: 'kip:principal:observer-rel017',
          observed_at: row.observed_at
        }
      }
      return { attemptsMap, outcomesMap }
    }

    const baseMaps = await collectReplayMaps(baseAttempts, baseOutcomes)
    const trialBasis = (await brain.read(SPACE, 'FIND(?b) WHERE { ?p PROPOSITION (id: "P-1") ?b BELIEF (?p) }', {}, raw))[0].basis
    const trialReplay = await brain.putArtifact(
      SPACE,
      {
        rule,
        parameters,
        basis: trialBasis,
        baseline_attempts: baseMaps.attemptsMap,
        baseline_outcomes: baseMaps.outcomesMap
      },
      [revId, ...baseAttempts, ...baseOutcomes],
      raw
    )
    const trialRecord = {
      revision_refs: [revId],
      basis: trialBasis,
      rule: rulePin,
      parameters: paramPin,
      baseline_attempt_refs: baseAttempts,
      baseline_outcome_refs: baseOutcomes,
      comparability: {
        method: 'stratified',
        environment_digest: envDigest,
        strata_weights: { all: 1 },
        metric: 'success',
        minimum_effect: 0,
        uncertainty_rule: 'hoeffding',
        missingness_policy: 'count_as_failure',
        observer_control_digest: observerControlDigest,
        sampling_unit: 'attempt',
        correlation_policy: 'independent'
      },
      quota: 3,
      observation_window: 'one_action',
      replay_artifact: trialReplay,
      evaluation_policy: {
        id: 'rel017-policy',
        version: '1',
        content_digest: policyDigest
      }
    }
    const trialRes = await brain.kipOk(
      SPACE,
      `CREATE ACTIVITY ?tr {
        SET FIELDS { activity_class: "trial_open", status: "completed" }
        SET FACET "TrialRecord" ${JSON.stringify(trialRecord)}
        SET STRUCTURAL { ("inputs", :rev) }
      }`,
      { rev: revId },
      raw
    )
    const trialId = trialRes.handles.tr

    const actCutoff = new Date().toISOString()
    const actReplay = await brain.putArtifact(
      SPACE,
      {
        rule,
        parameters,
        trial_record: trialRecord,
        attempts: baseMaps.attemptsMap,
        outcomes: baseMaps.outcomesMap
      },
      [revId, trialId, ...baseAttempts, ...baseOutcomes],
      raw
    )
    const actEval17 = {
      trial_ref: trialId,
      revision_refs: [revId],
      from_status: 'proposed',
      to_status: 'trialed',
      rule_digest: rulePin.content_digest,
      parameters_digest: paramPin.content_digest,
      cutoff: actCutoff,
      attempt_refs: [],
      outcome_refs: [],
      excluded_samples: [],
      missing_attempt_refs: [],
      comparison: { status: 'insufficient', effect: null, uncertainty: { method: 'hoeffding', alpha: 0.8 } },
      replay_artifact: actReplay
    }
    await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE ACTIVITY ?v {
          SET FIELDS { activity_class: "lifecycle_verdict", status: "completed" }
          SET FACET "EvaluationRecord" ${JSON.stringify(actEval17)}
          SET STRUCTURAL { ("inputs", :rev) ("inputs", :tr) ("outputs", :sk) }
        }
        UPDATE :sk SET ATTRIBUTES { status: "trialed" } SET STRUCTURAL { ("current_trial", :tr) ("current_evaluation", ?v) } EXPECT VERSION 1
      }`,
      {
        rev: revId,
        tr: trialId,
        sk: skId
      },
      raw
    )

    const t1 = await runAttemptAndOutcome('t1', [revId], trialId, 'success')
    const t2 = await runAttemptAndOutcome('t2', [revId], trialId, 'success')
    const t3 = await runAttemptAndOutcome('t3', [revId], trialId, 'success')
    const treatAttempts = [t1.attId, t2.attId, t3.attId]
    const treatOutcomes = [t1.outId, t2.outId, t3.outId]
    await sleep(5)
    const adoptCutoff = new Date().toISOString()

    const allMaps = await collectReplayMaps([...treatAttempts, ...baseAttempts], [...treatOutcomes, ...baseOutcomes])
    const adoptReplay = await brain.putArtifact(
      SPACE,
      {
        rule,
        parameters,
        trial_record: trialRecord,
        attempts: allMaps.attemptsMap,
        outcomes: allMaps.outcomesMap
      },
      [revId, trialId, ...treatAttempts, ...baseAttempts, ...treatOutcomes, ...baseOutcomes],
      raw
    )
    const round12 = (n) => Math.round(n * 1e12) / 1e12
    const radius = Math.sqrt(Math.log(2 / 0.8) / 6) + Math.sqrt(Math.log(2 / 0.8) / 6)
    const adoptEval17 = {
      trial_ref: trialId,
      revision_refs: [revId],
      from_status: 'trialed',
      to_status: 'adopted',
      rule_digest: rulePin.content_digest,
      parameters_digest: paramPin.content_digest,
      cutoff: adoptCutoff,
      attempt_refs: treatAttempts,
      outcome_refs: treatOutcomes,
      excluded_samples: [],
      missing_attempt_refs: [],
      comparison: {
        status: 'improved',
        effect: 1,
        uncertainty: {
          method: 'hoeffding',
          alpha: 0.8,
          lower_bound: round12(1 - radius),
          radius: round12(radius)
        }
      },
      replay_artifact: adoptReplay
    }
    const adoptRes = await brain.kipOk(
      SPACE,
      `MUTATE {
        CREATE ACTIVITY ?v {
          SET FIELDS { activity_class: "lifecycle_verdict", status: "completed" }
          SET FACET "EvaluationRecord" ${JSON.stringify(adoptEval17)}
          SET STRUCTURAL { ("inputs", :rev) ("inputs", :tr) ("outputs", :sk) }
        }
        UPDATE :sk SET ATTRIBUTES { status: "adopted" } SET STRUCTURAL { ("current_trial", :tr) ("current_evaluation", ?v) } EXPECT VERSION 2
      }`,
      {
        rev: revId,
        tr: trialId,
        sk: skId
      },
      raw
    )
    const evalId = adoptRes.handles.v

    const readComputedState = async () => {
      const grade = (await brain.read(SPACE, 'FIND(?s.facets["GradingState"]) WHERE { ?s CONCEPT {id: :sk} }', { sk: skId }, raw))[0]
      const valRev = (await brain.read(SPACE, 'FIND(?r._system.dependency_validity.status) WHERE { ?r CONCEPT {id: :rev} }', { rev: revId }, raw))[0]
      const valIns = (await brain.read(SPACE, 'FIND(?c._system.dependency_validity.status) WHERE { ?c CONCEPT {id: :id} }', { id: insId }, raw))[0]
      const derivedIns = (await brain.read(SPACE, 'FIND(?x.id) WHERE { STRUCTURAL (:ins, "derived_from", ?x) } ORDER BY ?x.id', { ins: insId }, raw))
      const derivedRev = (await brain.read(SPACE, 'FIND(?x.id) WHERE { STRUCTURAL (:rev, "derived_from", ?x) } ORDER BY ?x.id', { rev: revId }, raw))
      const derivedSk = (await brain.read(SPACE, 'FIND(?x.id) WHERE { STRUCTURAL (:sk, "derived_from", ?x) } ORDER BY ?x.id', { sk: skId }, raw))
      const compiledFrom = (await brain.read(SPACE, 'FIND(?x.id) WHERE { STRUCTURAL (:sk, "compiled_from", ?x) } ORDER BY ?x.id', { sk: skId }, raw))
      const compiledBy = (await brain.read(SPACE, 'FIND(?x.id) WHERE { STRUCTURAL (:sk, "compiled_by", ?x) }', { sk: skId }, raw))
      const consolidatedTo = (await brain.read(SPACE, 'FIND(?x.id) WHERE { STRUCTURAL (:exp, "consolidated_to", ?x) } ORDER BY ?x.id', { exp: expId }, raw))
      const brief = await brain.memory(
        SPACE,
        {
          operation: 'recall',
          requires: ['memory_basic', 'memory_experience', 'memory_learning'],
          input: { target_ref: skId }
        },
        raw
      )
      const proc = (brief.result?.items ?? []).find((i) => i.role === 'procedure')
      return { grade, valRev, valIns, derivedIns, derivedRev, derivedSk, compiledFrom, compiledBy, consolidatedTo, standing: proc?.standing ?? null }
    }

    const readAuthoritativeSnapshot = async () => {
      const rev = (await brain.read(SPACE, 'FIND(?c._system.version, ?c.attributes) WHERE { ?c CONCEPT {id: :id} }', { id: revId }, raw))[0]
      const sk = (await brain.read(SPACE, 'FIND(?c._system.version, ?c.attributes, ?c.structural["kip://profiles/cognitive-memory@2.0.0/current_revision"], ?c.structural["kip://profiles/cognitive-memory@2.0.0/current_evaluation"]) WHERE { ?c CONCEPT {id: :id} }', { id: skId }, raw))[0]
      const tr = (await brain.read(SPACE, 'FIND(?x._system.version, ?x.facets["TrialRecord"]) WHERE { ?x ACTIVITY {id: :id} }', { id: trialId }, raw))[0]
      const ev = (await brain.read(SPACE, 'FIND(?x._system.version, ?x.facets["EvaluationRecord"]) WHERE { ?x ACTIVITY {id: :id} }', { id: evalId }, raw))[0]
      const comp = (await brain.read(SPACE, 'FIND(?x._system.version, ?x.facets["DependencyBasis"]) WHERE { ?x ACTIVITY {id: :id} }', { id: compActId }, raw))[0]
      const cons = (await brain.read(SPACE, 'FIND(?x._system.version, ?x.facets["DependencyBasis"]) WHERE { ?x ACTIVITY {id: :id} }', { id: consActId }, raw))[0]
      return { rev, sk, tr, ev, comp, cons }
    }

    const beforeComputed = await readComputedState()
    const beforeAuth = await readAuthoritativeSnapshot()

    // Reject conflicting writable duplicates for GradingState and all 4 computed lineage fields.
    const writeGrade = await brain.kip(
      SPACE,
      { command: 'UPDATE :sk SET FACET "GradingState" {success_count: 99, graded_count: 99} EXPECT VERSION 3', parameters: { sk: skId } },
      raw
    )
    const writeDerived = await brain.kip(
      SPACE,
      { command: 'UPDATE :ins SET STRUCTURAL { ("derived_from", "E-1") }', parameters: { ins: insId } },
      raw
    )
    const writeCompiledFrom = await brain.kip(
      SPACE,
      { command: 'UPDATE :sk SET STRUCTURAL { ("compiled_from", "C-1") } EXPECT VERSION 3', parameters: { sk: skId } },
      raw
    )
    const writeCompiledBy = await brain.kip(
      SPACE,
      { command: 'UPDATE :sk SET STRUCTURAL { ("compiled_by", :cons) } EXPECT VERSION 3', parameters: { sk: skId, cons: consActId } },
      raw
    )
    const writeConsolidatedTo = await brain.kip(
      SPACE,
      { command: 'UPDATE :exp SET STRUCTURAL { ("consolidated_to", "C-1") }', parameters: { exp: expId } },
      raw
    )

    // Verify exported Capsule carries zero materialized GradingState or computed lineage fields,
    // then restart `anda_brain` to drop all in-memory view/dependency caches and rebuild from disk!
    const exported = await brain.kipOk(
      SPACE,
      'EXPORT CAPSULE ?x WHERE { ?x CONCEPT {id: :sk} UNION { ?x CONCEPT {id: :ins} } UNION { ?x CONCEPT {id: :exp} } }',
      { sk: skId, ins: insId, exp: expId },
      raw
    )
    const noPersistedMaterialization = (exported.payload?.records ?? []).every((rec) => {
      const hasGrading = Object.keys(rec.facets ?? {}).some((k) => k.endsWith('/GradingState'))
      const hasLineage = Object.keys(rec.structural ?? {}).some((k) =>
        ['/derived_from', '/compiled_from', '/compiled_by', '/consolidated_to'].some((s) => k.endsWith(s))
      )
      return !hasGrading && !hasLineage
    })

    await brain.restart()

    const afterComputed = await readComputedState()
    const afterAuth = await readAuthoritativeSnapshot()

    const expectedBasisIds = ['A-1', expId].sort()
    const expectedSkillDerivedIds = ['A-1', expId, revId, trialId].sort()
    const lineageMatchesBasis =
      canonicalJson(afterComputed.derivedIns) === canonicalJson(expectedBasisIds) &&
      canonicalJson(afterComputed.derivedRev) === canonicalJson(expectedBasisIds) &&
      canonicalJson(afterComputed.derivedSk) === canonicalJson(expectedSkillDerivedIds) &&
      canonicalJson(afterComputed.compiledFrom) === canonicalJson([expId]) &&
      canonicalJson(afterComputed.compiledBy) === canonicalJson([compActId]) &&
      canonicalJson(afterComputed.consolidatedTo) === canonicalJson([insId, revId, skId].sort())

    const rebuiltEqual =
      noPersistedMaterialization &&
      lineageMatchesBasis &&
      canonicalJson(beforeComputed) === canonicalJson(afterComputed) &&
      afterComputed.grade?.revision_ref === revId &&
      afterComputed.grade?.evaluation_ref === evalId &&
      afterComputed.grade?.graded_count === 3 &&
      afterComputed.grade?.success_count === 3 &&
      afterComputed.grade?.failure_count === 0 &&
      afterComputed.valRev === 'current' &&
      afterComputed.valIns === 'current' &&
      afterComputed.standing === 'validated'

    const allDuplicatesRejected =
      [writeGrade, writeDerived, writeCompiledFrom, writeCompiledBy, writeConsolidatedTo].every(
        (r) => r.status === 'failed' && errorCode(r) === 'ConstraintViolation'
      )

    return {
      observed: {
        rebuilt_grades_equal: rebuiltEqual,
        conflicting_lineage_rejected: allDuplicatesRejected
      },
      state: {
        authoritative_records_unchanged: canonicalJson(beforeAuth) === canonicalJson(afterAuth)
      }
    }
  }
}

let model = null
let brain = null
let dir = null
let state = {}

async function teardown() {
  await brain?.stop()
  await model?.stop()
  if (dir) await rm(dir, { recursive: true, force: true })
  brain = model = dir = null
}

async function launch() {
  await teardown()
  dir = await mkdtemp(path.join(os.tmpdir(), 'anda-brain-conformance-'))
  model = new ControlledModel()
  await model.start()
  brain = new BrainProcess(dir, model)
  await brain.start()
  await brain.createSpace(SPACE)
  await brain.createSpace(OTHER_SPACE)
}

export default {
  async describe() {
    await launch()
    const info = await brain.call('GET', '/info')
    const described = await brain.call('POST', `/v1/${SPACE}/execute_kip_readonly`, {
      command: 'DESCRIBE CAPABILITIES'
    })
    const registry = described.results?.[0]?.result?.supported?.registry ?? {}
    const capabilities = []
    if (info.memory_interface?.bundles?.includes('memory_basic')) capabilities.push('memory_interface')
    // Probe full runtime capabilities on OTHER_SPACE without altering SPACE's default `memory_basic` configuration.
    const runtimeProbe = await brain.hostControl(OTHER_SPACE, {
      action: 'configure_capabilities',
      bundles: ['memory_basic', 'memory_experience', 'memory_learning'],
      durable_brain_runtime: true,
      receiver_fencing: true
    })
    const otherDesc = await brain.call('POST', `/v1/${OTHER_SPACE}/execute_kip_readonly`, {
      command: 'DESCRIBE CAPABILITIES'
    })
    const otherReg = otherDesc.results?.[0]?.result?.supported?.registry ?? {}
    if (runtimeProbe.status === 'succeeded') {
      const probedBundles = otherReg.memory_interface?.bundles ?? []
      if (probedBundles.includes('memory_experience')) capabilities.push('memory_experience')
      if (probedBundles.includes('memory_learning')) capabilities.push('memory_learning')
    }
    for (const cap of [
      'recording_repair',
      'dependency_validity',
      'list_dependents',
      'capsule_export',
      'capsule_import',
      'prospective_trials',
      'durable_brain_runtime',
      'receiver_fencing'
    ]) {
      if (registry[cap] === true || otherReg[cap] === true) {
        capabilities.push(cap)
      } else {
        const probe = await brain.kip(OTHER_SPACE, {
          request: {
            kip: '2.0',
            requires: { [cap]: true },
            operations: [{ command: 'DESCRIBE PRIMER' }]
          }
        })
        if (probe.status === 'succeeded') capabilities.push(cap)
      }
    }
    await teardown()
    return { kind: 'engine', name: 'anda_brain', version: info.version, capabilities }
  },

  async seed(fixture) {
    if (fixture?.reset === false && brain) return
    await launch()
    state = {}
  },

  async harness(action, args) {
    if (!['exercise_memory_interface_scenario', 'exercise_memory_reliability_scenario'].includes(action)) {
      throw new Error(`unsupported harness action ${action}`)
    }
    const run = scenarios[args.id]
    if (!run) {
      throw new Error(`${args.id} is not implemented by this engine adapter`)
    }
    const raw = []
    try {
      const outcome = await run(brain, model, raw)
      state = outcome.state
      return { observed: outcome.observed, raw_responses: raw }
    } catch (error) {
      await teardown()
      throw error
    }
  },

  async inspect() {
    const current = state
    await teardown()
    return current
  }
}
