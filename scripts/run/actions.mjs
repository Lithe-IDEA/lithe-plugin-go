// Integration test: the real backend plans runs; the real language tool executes
// those plans in paths containing spaces and Unicode. No installed plugin is changed.
import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import {dirname, join, resolve} from 'node:path';
import {fileURLToPath} from 'node:url';
import {performance} from 'node:perf_hooks';
import {Client} from './client.mjs';

const repository = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const language = 'go';
const backend = resolve(process.argv[2] ?? join(repository, '.artifacts/backend-windows-x64/backend.exe'));
const stage = join(repository, '.artifacts/run');
mkdirSync(stage, {recursive: true});
const root = mkdtempSync(join(stage, 'project with spaces 中文 '));
const reference = {contextID: 'run-test', generation: 1};
const context = {...reference, authority: {kind: 'local'}, folders: [{rootID: 'root', path: root}]};
const results = [];
const launches = [];
const events = [];
let snapshot, saveFailure = false, operation = 0;
let registered;
const registration = new Promise(resolve => {registered = resolve;});
const source = 'package main\nimport "fmt"\nfunc main() { fmt.Println(message()) }\n';
const testSource = 'package main\nimport "testing"\nfunc TestSelected(t *testing.T) { t.Log("SELECTED_OK") }\nfunc TestSibling(t *testing.T) { t.Fatal("SIBLING_MUST_NOT_RUN") }\n';
const relative = 'cmd/hello/main.go';
const testRelative = 'cmd/hello/main_test.go';
function write(path, text) {const target=join(root,path);mkdirSync(dirname(target),{recursive:true});writeFileSync(target,text);}
write(relative, source);
write('cmd/hello/helper.go', 'package main\nfunc message() string { return "MAIN_OK" }\n');
write(testRelative, testSource);
write('go.mod', 'module example.com/run-actions\ngo 1.23\n');
const digestBefore = createHash('sha256').update(readFileSync(backend)).digest('hex');
const client = new Client(backend, [], {cwd: repository, windowsHide: true, hostRequests: {
  'lithe/host/getCapabilities': () => ({services: {
    editor: {methods: ['lithe/host/editor/registerActions']}, run: {methods: ['lithe/host/run/start']},
  }}),
  'lithe/host/workspace/listContexts': () => ({contexts: [context]}),
  'lithe/host/workspace/getContext': () => context,
  'lithe/host/editor/registerActions': params => {registered(params);return {subscriptionID: `actions-${++operation}`};},
  'lithe/host/subscriptions/dispose': () => ({}),
  'lithe/host/documents/getSnapshot': () => snapshot,
  'lithe/host/documents/list': () => ({documents: [snapshot.document]}),
  'lithe/host/documents/save': () => {events.push('save');if(saveFailure)throw Error('test save refused');write(snapshot.document.path,snapshot.text);return {document:snapshot.document};},
  'lithe/host/run/start': params => {events.push('start');launches.push(params);return {runID:`run-${launches.length}`};},
}});
function invoke(functionID, params) {
  return client.request('lithe/function/invoke', {context: reference, operationID: `run-${++operation}`, functionID, params}, 15000);
}
function setDocument(path, text, version=1) {snapshot={document:{documentID:'document',version,path},text};}
function click(action, version=snapshot.document.version) {return invoke(`${language}.runAction`,{documentID:'document',expectedVersion:version,actionID:action.id,data:action.invoke.params});}
async function check(name, test) {const started=performance.now();await test();results.push({name,milliseconds:Math.round(performance.now()-started)});console.log(`PASS ${name}`);}
function execute(plan) {
  assert.equal(plan.process.executable.kind,'tool');
  const command = process.env.GO ?? 'go';
  const run=spawnSync(command,plan.process.arguments,{cwd:join(root,plan.process.workingDirectory),env:{...process.env,...plan.process.environment},encoding:'utf8',timeout:60000,maxBuffer:4*1024*1024,windowsHide:true});
  assert.ifError(run.error);assert.equal(run.status,0,run.stdout+run.stderr);return run.stdout+run.stderr;
}
try {
  await client.request('initialize',{capabilities:{experimental:{litheFunctions:{versions:[0]},litheLogging:{versions:[0]}}}},10000);
  client.notify('initialized',{});
  let timer;try {await Promise.race([registration,new Promise((_,reject)=>{timer=setTimeout(()=>reject(Error('Action registration timed out')),10000);})]);}finally{clearTimeout(timer);}
  setDocument(relative,source);
  const main = (await invoke(`${language}.collectActions`,snapshot)).actions.find(action=>action.icon==='run');
  assert.ok(main,'main action');
  await check('current file runs its complete package',async()=>{events.length=0;await click(main);assert.deepEqual(events,['save','start']);assert.match(execute(launches.at(-1)),/MAIN_OK/);});
  setDocument(testRelative,testSource);
  const actions=(await invoke(`${language}.collectActions`,snapshot)).actions;
  const selected=actions.find(action=>action.title==='TestSelected');
  assert.ok(selected,'individual test action');assert.ok(actions.find(action=>action.icon==='run-all'));
  await check('one test excludes a failing sibling',async()=>{await click(selected);const output=execute(launches.at(-1));assert.doesNotMatch(output,/SIBLING_MUST_NOT_RUN/);});
  await check('stale version never saves or starts',async()=>{events.length=0;await assert.rejects(click(selected,0));assert.deepEqual(events,[]);});
  await check('removed declaration never starts',async()=>{setDocument(testRelative,'package main\n',2);events.length=0;await assert.rejects(click(selected));assert.deepEqual(events,[]);});
  setDocument(testRelative,testSource,3);
  await check('save failure blocks execution',async()=>{events.length=0;saveFailure=true;try{await assert.rejects(click(selected));assert.deepEqual(events,['save']);}finally{saveFailure=false;}});
  await check('rerun revalidates and saves the live version',async()=>{events.length=0;await invoke(`${language}.rerun`,selected.invoke.params);assert.deepEqual(events,['save','start']);});
  await check('unsafe paths are rejected',async()=>{for(const path of ['../main.go','C:/main.go','a\\main.go','/main.go'])await assert.rejects(invoke(`${language}.collectActions`,{document:{path},text:source}));});
  assert.equal(createHash('sha256').update(readFileSync(backend)).digest('hex'),digestBefore);
  writeFileSync(join(stage,'evidence.json'),JSON.stringify({platform:process.platform,architecture:process.arch,results,fixtures:[{path:relative,text:source,actions:[main]},{path:testRelative,text:testSource,actions}],commands:launches.map(value=>value.process)},null,2));
} finally {
  try {await client.request('shutdown',null,5000);client.notify('exit');}catch {}
  await client.close();
  rmSync(root,{recursive:true,force:true});
}
