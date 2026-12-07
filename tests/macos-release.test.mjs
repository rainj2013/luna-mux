import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import { chmod, copyFile, mkdir, mkdtemp, readFile, readdir, rm, symlink, writeFile } from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { promisify } from 'node:util'
import test, { describe } from 'node:test'

const exec = promisify(execFile)
const script = new URL('../scripts/release-macos.sh', import.meta.url)
const releaseTest = process.platform === 'win32' ? test.skip : test

// Stand in for macOS tools, never using real certificates, a keychain, or Apple.
// Uses POSIX /bin/sh instead of spawning Node.js per tool invocation to keep the
// 22-scenario suite fast and deterministic.
const shellMock = `#!/bin/sh
cmd=$(basename "$0")
sub=$1
if [ "$MOCK_FAIL_TOOL" = "$cmd" ] || { [ "$MOCK_FAIL_TOOL" = "stapler" ] && [ "$cmd" = "xcrun" ] && [ "$sub" = "stapler" ]; }; then
  exit 14
fi
check_private() {
  perm=$(/bin/ls -ld "$1" 2>/dev/null | cut -c 5-10)
  [ "$perm" = "------" ]
}
case "$cmd" in
  uname)
    printf 'Darwin\\n'
    ;;
  sleep)
    printf 'sleep %s\\n' "$sub" >> "$MOCK_EVENTS"
    ;;
  spctl|hdiutil)
    printf '%s\\n' "$cmd" >> "$MOCK_EVENTS"
    ;;
  codesign)
    printf 'codesign %s\\n' "$sub" >> "$MOCK_EVENTS"
    if [ "$sub" = "-dvv" ]; then
      printf 'Authority=%s\\n' "\${MOCK_SIGNER:-$APPLE_SIGNING_IDENTITY}" >&2
    fi
    if [ "$sub" = "-dv" ] || [ "$sub" = "-dvv" ]; then
      if [ "$MOCK_HARDENED" = "0" ]; then
        printf 'flags=0x0(none)\\n' >&2
      else
        printf 'flags=0x10000(runtime)\\n' >&2
      fi
    fi
    ;;
  security)
    printf 'security %s\\n' "$sub" >> "$MOCK_EVENTS"
    if [ "$sub" = "list-keychains" ]; then
      has_s=0
      for arg in "$@"; do
        [ "$arg" = "-s" ] && has_s=1
      done
      if [ "$has_s" -eq 0 ]; then
        printf '    "/tmp/Original Keychain.keychain-db"\\n'
      fi
    elif [ "$sub" = "import" ]; then
      if ! check_private "$2"; then
        exit 8
      fi
      if [ "$MOCK_IMPORT_FAIL" = "1" ]; then
        exit 9
      fi
    elif [ "$sub" = "find-identity" ]; then
      printf '1) FAKE "%s"\\n' "$APPLE_SIGNING_IDENTITY"
    fi
    ;;
  npm)
    printf 'bundle\\n' >> "$MOCK_EVENTS"
    if [ -n "$APPLE_CERTIFICATE$APPLE_CERTIFICATE_PASSWORD$APPLE_API_PRIVATE_KEY" ]; then
      exit 10
    fi
    root='app/native/target/x86_64-apple-darwin/release/bundle'
    bin="$root/macos/Luna Mux.app/Contents/MacOS"
    /bin/mkdir -p "$bin" "$root/dmg"
    printf '#!/bin/bash\\necho agent-browser-test\\n' > "$bin/agent-browser"
    /bin/chmod 0755 "$bin/agent-browser"
    printf 'signed installer fixture' > "$root/dmg/Luna Mux.dmg"
    bundles=''
    expect_bundles=0
    for arg in "$@"; do
      if [ "$expect_bundles" -eq 1 ]; then
        bundles=$arg
        expect_bundles=0
      elif [ "$arg" = "--bundles" ]; then
        expect_bundles=1
      fi
    done
    case ",$bundles," in
      *,app,*) ;;
      *) /bin/rm -rf "$root/macos" ;;
    esac
    ;;
  ditto)
    create=0
    prev=''
    last=''
    for arg in "$@"; do
      [ "$arg" = "-c" ] && create=1
      prev=$last
      last=$arg
    done
    if [ "$create" -eq 1 ]; then
      exec python3 -c 'import pathlib,sys,zipfile; p=pathlib.Path(sys.argv[1]); z=zipfile.ZipFile(sys.argv[2],"w"); [z.write(f,str(pathlib.Path(p.name)/f.relative_to(p))) for f in p.rglob("*")]; z.close()' "$prev" "$last"
    else
      exec python3 -c 'import pathlib,sys,zipfile; z=zipfile.ZipFile(sys.argv[1]); p=pathlib.Path(sys.argv[2]); z.extractall(p); [(p/i.filename).chmod((i.external_attr>>16)&0o777) for i in z.infolist()]' "$prev" "$last"
    fi
    ;;
  xcrun)
    printf 'xcrun %s %s\\n' "$1" "$2" >> "$MOCK_EVENTS"
    if [ "$1" = "stapler" ] && [ "$2" = "validate" ]; then
      if [ "$MOCK_STAPLER_INVALID" = "1" ]; then
        printf 'The ticket is invalid. The validate action failed! Error 68.\\n' >&2
        exit 68
      fi
      counter="$MOCK_EVENTS.stapler-attempts"
      count=0
      [ -f "$counter" ] && count=$(/bin/cat "$counter")
      count=$((count + 1))
      printf '%s' "$count" > "$counter"
      limit=\${MOCK_STAPLER_NETWORK_FAILURES:-0}
      if [ "$count" -le "$limit" ]; then
        printf 'Error Domain=NSURLErrorDomain Code=-1005 "The network connection was lost."\\n' >&2
        exit 68
      fi
    elif [ "$1" = "stapler" ] && [ "$2" = "staple" ]; then
      case "$3" in
        *.dmg) printf '.ticket' >> "$3" ;;
      esac
    elif [ "$1" = "notarytool" ]; then
      key=''
      expect_key=0
      for arg in "$@"; do
        [ "$arg" = "--issuer" ] && exit 11
        if [ "$expect_key" -eq 1 ]; then
          key=$arg
          expect_key=0
        elif [ "$arg" = "--key" ]; then
          expect_key=1
        fi
      done
      if ! check_private "$key"; then
        exit 12
      fi
      if [ "$MOCK_NOTARY_BLOCK" = "1" ] && [ "$2" = "wait" ]; then
        printf 'notarization-wait\\n' >> "$MOCK_EVENTS"
        /bin/sleep 0.1
        kill -TERM "$PPID" 2>/dev/null || true
        exit 143
      fi
      printf '{"status":"%s","id":"00000000-0000-4000-8000-000000000001"}\\n' "\${MOCK_NOTARY_STATUS:-Accepted}"
      if [ "$MOCK_NOTARY_TIMEOUT" = "1" ] && [ "$2" = "wait" ]; then
        exit 13
      fi
    fi
    ;;
esac
`

async function scenario(t, overrides = {}) {
  const directory = await mkdtemp(path.join(os.tmpdir(), 'luna-release-test-'))
  t.after(() => rm(directory, { recursive: true, force: true }))
  const bin = path.join(directory, 'bin')
  const runner = path.join(directory, 'runner')
  await mkdir(bin)
  await mkdir(runner)
  const shellMockPath = path.join(bin, 'mock.sh')
  await writeFile(shellMockPath, shellMock)
  await chmod(shellMockPath, 0o755)
  for (const name of ['uname', 'security', 'npm', 'codesign', 'xcrun', 'spctl', 'hdiutil', 'ditto', 'sleep']) {
    await symlink(shellMockPath, path.join(bin, name))
  }
  const localScript = path.join(directory, 'release-macos.sh')
  await copyFile(script, localScript)
  for (const name of ['finalize-macos-notarization.sh', 'macos-notarization-checkpoint.py']) {
    await copyFile(new URL('../scripts/' + name, import.meta.url), path.join(directory, name))
  }
  const events = path.join(directory, 'events')
  const env = {
    ...process.env,
    PATH: `${bin}${path.delimiter}${process.env.PATH}`,
    RUNNER_TEMP: runner,
    MOCK_EVENTS: events,
    GITHUB_REPOSITORY: 'test-owner/test-repo',
    GITHUB_SHA: '0123456789abcdef0123456789abcdef01234567',
    GITHUB_REF_NAME: 'v0.6.3',
    APPLE_CERTIFICATE: Buffer.from('FAKE_CERTIFICATE_SENTINEL').toString('base64'),
    APPLE_CERTIFICATE_PASSWORD: 'FAKE_PASSWORD_SENTINEL',
    APPLE_SIGNING_IDENTITY: 'Developer ID Application: Test (FAKE_TEAM)',
    APPLE_API_KEY: 'FAKE_KEY_ID',
    APPLE_API_PRIVATE_KEY: 'FAKE_PRIVATE_KEY_SENTINEL',
    ...overrides
  }
  let error
  let output
  let log = ''
  try {
    output = await exec('/bin/bash', [localScript, 'x86_64-apple-darwin', 'x64'], { cwd: directory, env, timeout: 15000 })
    log += `${output.stdout}\n${output.stderr}`
    output = await exec('/bin/bash', [path.join(directory, 'finalize-macos-notarization.sh'), 'x86_64-apple-darwin', 'x64'], { cwd: directory, env, timeout: 15000 })
    log += `${output.stdout}\n${output.stderr}`
  } catch (caught) {
    error = caught
    output = caught
    log += `${output.stdout}\n${output.stderr}`
  }
  for (const secret of [env.APPLE_CERTIFICATE, env.APPLE_CERTIFICATE_PASSWORD, env.APPLE_API_PRIVATE_KEY, 'FAKE_CERTIFICATE_SENTINEL']) {
    if (secret) assert.ok(!log.includes(secret), 'credentials must not appear in output')
  }
  assert.deepEqual(await readdir(runner), [], 'temporary credentials must be removed')
  return { directory, error, log, env, eventsPath: events, events: await readFile(events, 'utf8').catch(() => '') }
}

describe('macOS release workflow', { concurrency: 4 }, () => {
releaseTest('accepted notarization verifies and collects only the DMG, then removes credentials', async (t) => {
  const result = await scenario(t)
  assert.ifError(result.error)
  assert.deepEqual(await readdir(path.join(result.directory, 'release-assets')), ['Luna-Mux_macos-x64.dmg'])
  assert.match(result.events, /xcrun stapler staple/)
  assert.match(result.events, /spctl/)
  assert.match(result.events, /hdiutil/)
  assert.match(result.events, /security delete-keychain/)
  assert.deepEqual(await readdir(path.join(result.directory, 'notarization-pending/x64')), ['Luna-Mux_macos-x64.dmg', 'app.zip', 'manifest.json'])
})

releaseTest('a timed-out submission resumes original signed bytes without building, signing, or submitting again', async (t) => {
  const result = await scenario(t, { MOCK_NOTARY_STATUS: 'In Progress', MOCK_NOTARY_TIMEOUT: '1' })
  assert.ok(result.error)
  const checkpoint = path.join(result.directory, 'notarization-pending/x64')
  const before = await readFile(path.join(checkpoint, 'Luna-Mux_macos-x64.dmg'))
  await rm(path.join(result.directory, 'app'), { recursive: true })
  await writeFile(result.eventsPath, '')
  const env = { ...result.env, MOCK_NOTARY_STATUS: 'Accepted', MOCK_NOTARY_TIMEOUT: '0', APPLE_CERTIFICATE: '', APPLE_CERTIFICATE_PASSWORD: '' }
  await exec('/bin/bash', [path.join(result.directory, 'finalize-macos-notarization.sh'), 'x86_64-apple-darwin', 'x64'], { cwd: result.directory, env })
  const events = await readFile(result.eventsPath, 'utf8')
  assert.doesNotMatch(events, /bundle|security|notarytool submit|codesign --force/)
  assert.match(events, /notarytool wait/)
  assert.deepEqual(await readFile(path.join(checkpoint, 'Luna-Mux_macos-x64.dmg')), before)
  assert.deepEqual(await readFile(path.join(result.directory, 'release-assets/Luna-Mux_macos-x64.dmg')), Buffer.concat([before, Buffer.from('.ticket')]))
})

releaseTest('transient Apple ticket network errors retry validation before publishing', async (t) => {
  const result = await scenario(t, { MOCK_STAPLER_NETWORK_FAILURES: '2' })
  assert.ifError(result.error)
  assert.equal((result.events.match(/xcrun stapler validate/g) || []).length, 4)
  assert.match(result.events, /sleep 10[\s\S]*sleep 20/)
  assert.match(result.events, /spctl/)
  assert.match(result.events, /hdiutil/)
  assert.equal((result.events.match(/notarytool submit/g) || []).length, 1)
  assert.equal((await readdir(path.join(result.directory, 'release-assets'))).length, 1)
})

releaseTest('persistent Apple ticket network errors stop after three attempts and preserve the checkpoint', async (t) => {
  const result = await scenario(t, { MOCK_STAPLER_NETWORK_FAILURES: '10' })
  assert.equal(result.error?.code, 68)
  assert.equal((result.events.match(/xcrun stapler validate/g) || []).length, 3)
  assert.equal((result.events.match(/sleep /g) || []).length, 2)
  assert.doesNotMatch(result.events, /spctl/)
  assert.equal((result.events.match(/hdiutil/g) || []).length, 1, 'only the pre-submission disk check runs')
  await assert.rejects(readdir(path.join(result.directory, 'release-assets')), { code: 'ENOENT' })
  assert.equal((await readFile(path.join(result.directory, 'notarization-pending/x64/Luna-Mux_macos-x64.dmg'))).toString(), 'signed installer fixture')
})

releaseTest('invalid Apple tickets fail immediately without network retries', async (t) => {
  const result = await scenario(t, { MOCK_STAPLER_INVALID: '1' })
  assert.equal(result.error?.code, 68)
  assert.equal((result.events.match(/xcrun stapler validate/g) || []).length, 1)
  assert.doesNotMatch(result.events, /sleep |spctl/)
  assert.equal((result.events.match(/hdiutil/g) || []).length, 1, 'only the pre-submission disk check runs')
  await assert.rejects(readdir(path.join(result.directory, 'release-assets')), { code: 'ENOENT' })
})

releaseTest('failure after stapling preserves an immutable checkpoint for another recovery', async (t) => {
  const result = await scenario(t, { MOCK_FAIL_TOOL: 'spctl' })
  assert.ok(result.error)
  const checkpoint = path.join(result.directory, 'notarization-pending/x64/Luna-Mux_macos-x64.dmg')
  const before = await readFile(checkpoint)
  assert.equal(before.toString(), 'signed installer fixture')
  await writeFile(result.eventsPath, '')
  await exec('/bin/bash', [path.join(result.directory, 'finalize-macos-notarization.sh'), 'x86_64-apple-darwin', 'x64'], {
    cwd: result.directory, env: { ...result.env, MOCK_FAIL_TOOL: '', APPLE_CERTIFICATE: '', APPLE_CERTIFICATE_PASSWORD: '' }
  })
  assert.deepEqual(await readFile(checkpoint), before)
  assert.doesNotMatch(await readFile(result.eventsPath, 'utf8'), /bundle|security|notarytool submit|codesign --force/)
})

releaseTest('preparation refuses an existing submitted checkpoint before any signing or submission', async (t) => {
  const result = await scenario(t, { MOCK_NOTARY_STATUS: 'In Progress', MOCK_NOTARY_TIMEOUT: '1' })
  await writeFile(result.eventsPath, '')
  await assert.rejects(exec('/bin/bash', [path.join(result.directory, 'release-macos.sh'), 'x86_64-apple-darwin', 'x64'], { cwd: result.directory, env: result.env }))
  assert.doesNotMatch(await readFile(result.eventsPath, 'utf8'), /bundle|security|notarytool|codesign/)
})

for (const [name, change] of [
  ['changed DMG bytes', async (directory) => writeFile(path.join(directory, 'notarization-pending/x64/Luna-Mux_macos-x64.dmg'), 'tampered')],
  ['different source commit', async (directory) => {
    const file = path.join(directory, 'notarization-pending/x64/manifest.json')
    const manifest = JSON.parse(await readFile(file, 'utf8'))
    manifest.sourceSha = 'f'.repeat(40)
    await writeFile(file, JSON.stringify(manifest))
  }],
  ['archive path traversal', async (directory) => {
    await exec('python3', ['-c', `import hashlib,json,pathlib,sys,zipfile
p=pathlib.Path(sys.argv[1])/'notarization-pending/x64'
with zipfile.ZipFile(p/'app.zip','w') as archive: archive.writestr('../escape','bad')
manifest=json.loads((p/'manifest.json').read_text())
manifest['appSha256']=hashlib.sha256((p/'app.zip').read_bytes()).hexdigest()
(p/'manifest.json').write_text(json.dumps(manifest))`, directory])
  }]
]) {
  releaseTest(`recovery rejects ${name} before querying Apple`, async (t) => {
    const result = await scenario(t, { MOCK_NOTARY_STATUS: 'In Progress', MOCK_NOTARY_TIMEOUT: '1' })
    await change(result.directory)
    await writeFile(result.eventsPath, '')
    await assert.rejects(exec('/bin/bash', [path.join(result.directory, 'finalize-macos-notarization.sh'), 'x86_64-apple-darwin', 'x64'], { cwd: result.directory, env: result.env }))
    assert.doesNotMatch(await readFile(result.eventsPath, 'utf8'), /notarytool/)
  })
}

test('native codesign includes certificate authorities at verbosity two', { skip: process.platform !== 'darwin' }, async () => {
  const { stderr } = await exec('/usr/bin/codesign', ['-dvv', '/usr/bin/true'])
  assert.match(stderr, /^Authority=/m)
})

for (const [name, overrides] of [
  ['missing credentials', { APPLE_API_PRIVATE_KEY: '' }],
  ['failed certificate import', { MOCK_IMPORT_FAIL: '1' }],
  ['rejected notarization', { MOCK_NOTARY_STATUS: 'Invalid' }],
  ['notarization timeout', { MOCK_NOTARY_STATUS: 'In Progress', MOCK_NOTARY_TIMEOUT: '1' }],
  ['cancellation during notarization', { MOCK_NOTARY_BLOCK: '1' }],
  ['signature verification failure', { MOCK_FAIL_TOOL: 'codesign' }],
  ['unexpected signing identity', { MOCK_SIGNER: 'Developer ID Application: Test (FAKE_TEAM) extra' }],
  ['missing hardened runtime', { MOCK_HARDENED: '0' }],
  ['ticket validation failure', { MOCK_FAIL_TOOL: 'stapler' }],
  ['Gatekeeper failure', { MOCK_FAIL_TOOL: 'spctl' }],
  ['DMG verification failure', { MOCK_FAIL_TOOL: 'hdiutil' }]
]) {
  releaseTest(`${name} stops artifact collection without logging credentials`, async (t) => {
    const result = await scenario(t, overrides)
    assert.ok(result.error)
    await assert.rejects(readFile(path.join(result.directory, 'release-assets/Luna-Mux_macos-x64.dmg')), { code: 'ENOENT' })
    if (name !== 'missing credentials') assert.match(result.events, /security delete-keychain/)
  })
}
})
