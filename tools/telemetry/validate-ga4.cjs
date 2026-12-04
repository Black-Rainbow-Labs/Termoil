#!/usr/bin/env node
// Posts one real request body for each telemetry event Termoil sends to GA4's validation endpoint,
// https://www.google-analytics.com/debug/mp/collect, which checks a body and stores nothing. Fails on any
// validation message. Telemetry contract v2, TDD task-3085 section 7, test 13 (task-3117).
//
// The bodies come from the same Rust functions the sender uses: the ignored unit test
// `telemetry::tests::write_one_body_for_each_event` writes them. The measurement id and API secret are read
// from the constants compiled into Termoil (`crates/termoil-app/src/telemetry/mod.rs`) and never printed.
//
// Usage: node tools/telemetry/validate-ga4.cjs

const { execFileSync } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');

const ROOT = path.resolve(__dirname, '..', '..');
const ENDPOINT = 'https://www.google-analytics.com/debug/mp/collect';

/**
 * Reads a string constant from the telemetry module's source.
 * @param source - the text of telemetry/mod.rs
 * @param name - the constant's name
 */
function rustConstant(source, name) {
  const match = source.match(new RegExp(`pub const ${name}: &str = "([^"]+)";`));
  if (!match) throw new Error(`${name} was not found in telemetry/mod.rs`);
  return match[1];
}

/**
 * Builds one body per event with the Rust payload functions and answers them, one string each.
 */
function buildBodies() {
  const out = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'termoil-ga4-')), 'bodies.jsonl');
  execFileSync('cargo', ['test', '--manifest-path', path.join(ROOT, 'Cargo.toml'), '-p', 'termoil-app', '--lib',
    'telemetry::tests::write_one_body_for_each_event', '--', '--ignored', '--exact'],
  { stdio: ['ignore', 'ignore', 'inherit'], env: { ...process.env, TERMOIL_CONTRACT_BODIES: out } });
  const bodies = fs.readFileSync(out, 'utf8').split('\n').filter((line) => line.trim());
  fs.rmSync(path.dirname(out), { recursive: true, force: true });
  return bodies;
}

/**
 * Posts one body to the validation endpoint and answers its validation messages.
 * @param url - the endpoint with the measurement id and secret in its query
 * @param body - the request body
 */
async function validate(url, body) {
  const response = await fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body });
  if (!response.ok) return [{ description: `HTTP ${response.status}` }];
  const answer = await response.json();
  return answer.validationMessages || [];
}

/**
 * Validates every event's body and exits non-zero when GA4 reports any problem.
 */
async function main() {
  const source = fs.readFileSync(path.join(ROOT, 'crates/termoil-app/src/telemetry/mod.rs'), 'utf8');
  const query = `measurement_id=${rustConstant(source, 'MEASUREMENT_ID')}&api_secret=${rustConstant(source, 'API_SECRET')}`;
  const bodies = buildBodies();
  let problems = 0;
  for (const body of bodies) {
    const name = JSON.parse(body).events.map((e) => e.name).join(',');
    const messages = await validate(`${ENDPOINT}?${query}`, body);
    console.log(`${messages.length ? 'FAIL' : 'ok  '} ${name}`);
    for (const m of messages) console.log(`     ${m.fieldPath || ''} ${m.validationCode || ''} ${m.description || ''}`);
    problems += messages.length;
  }
  console.log(`${bodies.length} bodies, ${problems} validation messages`);
  if (bodies.length === 0 || problems > 0) process.exit(1);
}

main().catch((error) => {
  console.error(error.message);
  process.exit(1);
});
