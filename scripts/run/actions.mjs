// Integration test: the real backend plans runs; the real language tool executes
// those plans in paths containing spaces and Unicode. A test function starts as a
// native test run (tests/start) where the host offers one and as a Run session
// otherwise; the same binary as the build provider runs go test -json and answers
// the Tests window's report. No installed plugin is changed.
import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import {dirname, join, resolve} from 'node:path';
import {fileURLToPath, pathToFileURL} from 'node:url';
import {performance} from 'node:perf_hooks';
import {Client} from './client.mjs';

const repository = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const language = 'go';
const backend = resolve(process.argv[2] ?? join(repository, '.artifacts/backend-windows-x64/backend.exe'));
const stage = join(repository, '.artifacts/run');
mkdirSync(stage, {recursive: true});
const root = mkdtempSync(join(stage, 'project with spaces 中文 '));
const reference = {contextID: 'run-test', generation: 1};
const initialize = {capabilities: {experimental: {litheFunctions: {versions: [0]}, litheLogging: {versions: [0]}}}};
const context = {...reference, authority: {kind: 'local'}, folders: [{rootID: 'root', path: root}]};
const results = [];
const launches = [];
const events = [];
const ensure = 'lithe/host/run/ensureConfiguration';
const configurations = [];
let refuseConfiguration = false;
let snapshot, saveFailure = false, operation = 0;
// Whether the fake host admits native test runs; off, it answers notFound like a
// host without a Go instance for the file, and the click falls back to Run.
let nativeTests = false;
const testStarts = [];
let resultPages = [];
let registered, missingMarks;
const unsupportedMarks = new Promise(resolve => {missingMarks = resolve;});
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
function createClient(runMethods) {
  return new Client(backend, [], {cwd: repository, windowsHide: true, notifications(method, params) {
    if (method === 'lithe/log' && params.code === 'go.modules.marksUnavailable') missingMarks(params);
  }, hostRequests: {
    'lithe/host/getCapabilities': () => ({services: {
      editor: {methods: ['lithe/host/editor/registerActions'], options: {actionIcons: ['run', 'run-all', 'test', 'test-passed', 'test-failed', 'test-skipped']}},
      run: {methods: runMethods}, tests: {methods: ['lithe/host/tests/start', 'lithe/host/tests/results']},
      workspace: {methods: ['lithe/host/workspace/listContexts', 'lithe/host/workspace/getFolders']},
    }}),
    'lithe/host/workspace/getFolders': () => ({folders: context.folders}),
    'lithe/host/tests/start': params => {
      if(!nativeTests)throw Object.assign(Error('no Go instance'),{rpcCode:-32004,data:{code:'plugin.host.notFound'}});
      events.push('tests');testStarts.push(params);return {runID:`tests-${testStarts.length}`};
    },
    'lithe/host/tests/results': params => resultPages[(params.offset??0)] ?? {tests: []},
    'lithe/host/workspace/listContexts': () => ({contexts: [context]}),
    'lithe/host/workspace/getContext': () => context,
    'lithe/host/editor/registerActions': params => {registered(params);return {subscriptionID: `actions-${++operation}`};},
    'lithe/host/subscriptions/dispose': () => ({}),
    'lithe/host/documents/getSnapshot': () => snapshot,
    'lithe/host/documents/list': () => ({documents: [snapshot.document]}),
    'lithe/host/documents/save': () => {events.push('save');if(saveFailure)throw Error('test save refused');write(snapshot.document.path,snapshot.text);return {document:snapshot.document};},
    'lithe/host/run/start': params => {events.push('start');launches.push(params);return {runID:`run-${launches.length}`};},
    [ensure]: params => {
      events.push('ensure');
      if (refuseConfiguration) throw Object.assign(Error('configuration changed'), {rpcCode: -32004, data: {code: 'plugin.host.diskChanged'}});
      configurations.push(params);
      return {configurationID: 'user:main', created: true};
    },
  }});
}
const client = createClient(['lithe/host/run/start', ensure]);
function invoke(functionID, params, connection=client) {
  return connection.request('lithe/function/invoke', {context: reference, operationID: `run-${++operation}`, functionID, params}, 15000);
}
function setDocument(path, text, version=1) {snapshot={document:{documentID:'document',version,path},text};}
function click(action, version=snapshot.document.version, connection=client) {
  return invoke(`${language}.runAction`, {
    documentID: 'document', expectedVersion: version, actionID: action.id, data: action.invoke.params,
  }, connection);
}
async function check(name, test) {const started=performance.now();await test();results.push({name,milliseconds:Math.round(performance.now()-started)});console.log(`PASS ${name}`);}
function execute(plan) {
  assert.equal(plan.process.executable.kind,'tool');
  const command = process.env.GO ?? 'go';
  const run=spawnSync(command,plan.process.arguments,{cwd:join(root,plan.process.workingDirectory),env:{...process.env,...plan.process.environment},encoding:'utf8',timeout:60000,maxBuffer:4*1024*1024,windowsHide:true});
  assert.ifError(run.error);assert.equal(run.status,0,run.stdout+run.stderr);return run.stdout+run.stderr;
}
async function checkMainConfigurations(main) {
  await check('a main action saves and starts one editable configuration for its package', async () => {
    events.length = 0;
    await click(main);
    assert.deepEqual(events, ['save', 'ensure']);
    assert.deepEqual(configurations.at(-1), {
      context: reference, buildSystemID: 'go', type: 'build', name: 'cmd/hello', cwd: 'cmd/hello',
      values: {runKind: 'directory', directory: 'cmd/hello'}, matchFields: ['runKind', 'directory'],
      select: true, start: 'run',
    });
    setDocument(relative, source, 2);
    await invoke('go.rerun', main.invoke.params);
    assert.deepEqual(events, ['save', 'ensure', 'save', 'ensure']);
    assert.deepEqual(configurations.at(-1), configurations.at(-2));
  });
  await check('an obsolete main action never creates a configuration', async () => {
    events.length = 0;
    await assert.rejects(click(main, 1));
    setDocument(relative, 'package main\n', 3);
    await assert.rejects(click(main));
    assert.deepEqual(events, []);
    setDocument(relative, source, 4);
  });
  await check('a refused configuration or failed save never starts an unconfigured process', async () => {
    events.length = 0;
    refuseConfiguration = true;
    try { await assert.rejects(click(main)); } finally { refuseConfiguration = false; }
    assert.deepEqual(events, ['save', 'ensure']);
    events.length = 0;
    saveFailure = true;
    try { await assert.rejects(click(main)); } finally { saveFailure = false; }
    assert.deepEqual(events, ['save']);
  });
  await check('same-named packages in nested modules and a workspace root remain distinct', async () => {
    write('服务 B/go.mod', 'module example.com/other\ngo 1.23\n');
    for (const [path, cwd, name] of [
      ['服务 B/cmd/hello/main.go', '服务 B/cmd/hello', '服务 B/cmd/hello'],
      ['main.go', '.', 'example.com/run-actions'],
    ]) {
      setDocument(path, 'package main\nfunc main() {}\n');
      const action = (await invoke('go.collectActions', snapshot)).actions.find(item => item.icon === 'run');
      events.length = 0;
      await click(action);
      assert.deepEqual(events, ['save', 'ensure']);
      const config = configurations.at(-1);
      assert.equal(config.cwd, cwd);
      assert.equal(config.name, name);
      assert.deepEqual(config.values, {runKind: 'directory', directory: cwd});
    }
  });
  await check('only the display name is shortened for deep Unicode package paths', async () => {
    const directory = `${'项'.repeat(43)}/${'目'.repeat(45)}/api`;
    setDocument(`${directory}/main.go`, 'package main\nfunc main() {}\n');
    const action = (await invoke('go.collectActions', snapshot)).actions.find(item => item.icon === 'run');
    await click(action);
    const config = configurations.at(-1);
    assert.equal(config.cwd, directory);
    assert.equal(config.values.directory, directory);
    assert.ok(Buffer.byteLength(config.name) <= 256);
    assert.ok(directory.endsWith(config.name) && config.name.endsWith('/api'));
  });
  setDocument(relative, source);
  await check('a host without ensureConfiguration runs the complete package directly', async () => {
    const legacy = createClient(['lithe/host/run/start']);
    try {
      await legacy.request('initialize', initialize, 10000);
      legacy.notify('initialized', {});
      events.length = 0;
      await click(main, snapshot.document.version, legacy);
      assert.deepEqual(events, ['save', 'start']);
      assert.match(execute(launches.at(-1)), /MAIN_OK/);
    } finally {
      try { await legacy.request('shutdown', null, 5000); legacy.notify('exit'); } catch {}
      await legacy.close();
    }
  });
  await check('a package outside any module keeps its direct run', async () => {
    const mod = readFileSync(join(root, 'go.mod'));
    rmSync(join(root, 'go.mod'));
    events.length = 0;
    try {
      await click(main);
      assert.deepEqual(events, ['save', 'start']);
      assert.match(execute(launches.at(-1)), /MAIN_OK/);
    } finally {
      write('go.mod', mod);
    }
  });
}
/** The same binary as the Go build provider: real go test -json in the module. */
async function providerChecks() {
  const output=[];
  const provider=new Client(backend,['--build-provider'],{cwd:root,windowsHide:true,notifications:(method,params)=>{if(method==='lithe/build/progress'&&params.output)output.push(params.output);}});
  const goroot=spawnSync(process.env.GO ?? 'go',['env','GOROOT'],{encoding:'utf8',windowsHide:true}).stdout.trim();
  const executable=join(goroot,'bin',process.platform==='win32'?'go.exe':'go');
  const request=(params,id)=>provider.request('lithe/build/test',{operationID:`test-${id}`,buildSystemID:'go',root:'.',options:{},optionArguments:[],environment:{},userArguments:[],tool:{executable},testResults:true,...params},120000);
  try {
    const initialized=await provider.request('initialize',{rootUri:pathToFileURL(root).href,capabilities:{experimental:{litheBuild:{versions:[0,1]},litheLogging:{versions:[0]}}}},10000);
    assert.ok(initialized.capabilities.experimental.litheBuild,'the provider negotiates litheBuild');
    provider.notify('initialized',{});
    const suite='example.com/run-actions/cmd/hello';
    await check('the provider runs one exact case and reports it',async()=>{
      const answer=await request({suite,case:'TestSelected'},1);
      assert.equal(answer.exitCode,0,answer.output);
      assert.deepEqual(answer.testResults.tests.map(test=>[test.suite,test.case,test.status]),[[suite,'TestSelected','passed']]);
      assert.match(answer.output,/SELECTED_OK/);assert.match(output.join(''),/SELECTED_OK/);
    });
    await check('the provider reports a failing case with its message and source line',async()=>{
      const answer=await request({suite},2);
      assert.equal(answer.exitCode,1);
      const sibling=answer.testResults.tests.find(test=>test.case==='TestSibling');
      assert.equal(sibling.status,'failed');assert.match(sibling.message,/SIBLING_MUST_NOT_RUN/);
      assert.equal(sibling.path,'cmd/hello/main_test.go');assert.equal(sibling.line,4);
    });
    await check('the provider refuses a package outside the module',async()=>{
      await assert.rejects(request({suite:'example.com/elsewhere'},3),/go.test.unsupportedSelector/);
    });
  } finally {
    try {await provider.request('shutdown',null,5000);provider.notify('exit');}catch {}
    await provider.close();
  }
}
async function checkModuleReadiness() {
  let listings = 0;
  let changed = false;
  let signal, marked;
  const updated = new Promise(resolve => { marked = resolve; });
  const observed = new Promise(resolve => { signal = resolve; });
  const probe = new Client(backend, [], {
    cwd: repository, windowsHide: true,
    hostRequests: {
      'lithe/host/getCapabilities': () => ({services: {
        workspace: {methods: ['lithe/host/workspace/listContexts', 'lithe/host/workspace/findFiles',
          'lithe/host/workspace/setDirectoryMarks']},
      }}),
      'lithe/host/workspace/listContexts': () => {
        listings++;
        if (changed) return {contexts: [context]};
        if (listings > 1) signal('unexpected retry');
        throw Error('listing unavailable');
      },
      'lithe/host/workspace/findFiles': () => ({matches: [{path: 'tools/go.mod'}, {path: 'vendor/demo/go.mod'}]}),
      'lithe/host/workspace/setDirectoryMarks': params => {
        marked(params.marks);
        return {};
      },
    },
    notifications(method, params) {
      if (method === 'lithe/log' && params.code === 'go.modules.contextsUnavailable') signal(params);
    },
  });
  let timer;
  try {
    await probe.request('initialize', initialize, 10000);
    // No initialized or workspace notification: the first query belongs to ready.
    const deadline = new Promise((_, reject) => {
      timer = setTimeout(() => reject(Error('No module sync result')), 10000);
    });
    const fact = await Promise.race([observed, deadline]);
    assert.equal(listings, 1, 'a host failure must not trigger readiness polling');
    assert.equal(fact.kind, 'degraded');
    assert.equal(fact.count, 1);
    changed = true;
    probe.notify('lithe/host/workspace/didChangeContexts', {revision: 2});
    assert.deepEqual(await Promise.race([updated, deadline]), [{path: 'tools', role: 'sources'}]);
    assert.equal(listings, 2);
  } finally {
    clearTimeout(timer);
    try { await probe.request('shutdown', null, 5000); probe.notify('exit'); } catch {}
    await probe.close();
  }
}

try {
  await check('module discovery reports one failed query and recovers on a context change', checkModuleReadiness);
  await client.request('initialize', initialize, 10000);
  client.notify('initialized',{});
  let timer;
  try {
    const [, fact] = await Promise.race([Promise.all([registration, unsupportedMarks]),
      new Promise((_, reject) => { timer = setTimeout(() => reject(Error('Action or module registration timed out')), 10000); })]);
    assert.equal(fact.kind, 'degraded');
    assert.equal(fact.count, 1);
  } finally {
    clearTimeout(timer);
  }
  setDocument(relative,source);
  const main = (await invoke(`${language}.collectActions`,snapshot)).actions.find(action=>action.icon==='run');
  assert.ok(main,'main action');
  await checkMainConfigurations(main);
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
  nativeTests = true;
  await check('a test function starts a native test run of its module',async()=>{
    events.length=0;await click(selected);assert.deepEqual(events,['save','tests']);
    const {context:_, ...params}=testStarts.at(-1);
    assert.deepEqual(params,{buildSystemID:'go',root:'.',suite:'example.com/run-actions/cmd/hello',case:'TestSelected',onFinish:'go.testsFinished'});
  });
  await check('a finished run marks the tests and redraws their file',async()=>{
    resultPages={0:{tests:[{suite:'example.com/run-actions/cmd/hello',case:'TestSelected',status:'passed'}],nextOffset:1},
      1:{tests:[{suite:'example.com/run-actions/cmd/hello',case:'TestSibling',status:'failed'},{suite:'example.com/run-actions/cmd/hello',case:'TestSibling/sub',status:'passed'}]}};
    const answer=await invoke(`${language}.testsFinished`,{runID:'tests-1',outcome:'failed',total:3});
    assert.deepEqual(answer,{documents:['document']});
    const icons=Object.fromEntries((await invoke(`${language}.collectActions`,snapshot)).actions.map(action=>[action.title,action.icon]));
    assert.equal(icons.TestSelected,'test-passed');assert.equal(icons.TestSibling,'test-failed');
  });
  await providerChecks();
  assert.equal(createHash('sha256').update(readFileSync(backend)).digest('hex'),digestBefore);
  writeFileSync(join(stage,'evidence.json'),JSON.stringify({platform:process.platform,architecture:process.arch,results,fixtures:[{path:relative,text:source,actions:[main]},{path:testRelative,text:testSource,actions}],commands:launches.map(value=>value.process)},null,2));
} finally {
  try {await client.request('shutdown',null,5000);client.notify('exit');}catch {}
  await client.close();
  rmSync(root,{recursive:true,force:true});
}
