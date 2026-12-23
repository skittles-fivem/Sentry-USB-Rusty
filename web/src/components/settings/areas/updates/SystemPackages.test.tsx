import assert from 'node:assert/strict'
import test from 'node:test'
import { act, createElement } from 'react'
import { Window } from 'happy-dom'
import { resetConfigDraftForTests } from '../../../../lib/settings/configDraft.ts'

test('the live output shows apt lines while an install runs', async () => {
  const win = new Window({ url: 'http://localhost/settings?area=updates' })
  class TestSocket { static OPEN = 1; readyState = 1; close() {}; send() {}; addEventListener() {}; removeEventListener() {} }
  const values = { window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, WebSocket: TestSocket, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const logReads: string[] = []
  globalThis.fetch = (input) => {
    const url = String(input)
    if (url === '/api/system/packages') return Promise.resolve(Response.json({ supported: true, state: 'installing', message: 'Setting up', progress: 40, checked_at: 1, pending: [] }))
    if (url === '/api/system/packages/log') {
      logReads.push(url)
      return Promise.resolve(Response.json({ lines: ['Unpacking openssl (3.5.4) ...', 'Setting up openssl (3.5.4) ...'], truncated: true, running: true }))
    }
    return Promise.resolve(Response.json({}))
  }
  const { createRoot } = await import('react-dom/client')
  const { SystemPackages } = await import('./SystemPackages.tsx')
  const container = win.document.createElement('div')
  win.document.body.append(container)
  const root = createRoot(container)
  try {
    await act(async () => root.render(createElement(SystemPackages)))
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)) })
    const out = container.querySelector('[data-testid="packages-live-output"]')
    assert.ok(out, 'the live output is shown while installing')
    assert.match(out.textContent!, /Setting up openssl/)
    assert.match(out.textContent!, /earlier lines left out/)
    assert.ok(logReads.length >= 1)
  } finally {
    const { wsClient } = await import('../../../../lib/ws.ts')
    wsClient.disconnect()
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})

test('the closed live output keeps polling during an install, so its summary line stays current', async () => {
  const win = new Window({ url: 'http://localhost/settings?area=updates' })
  class TestSocket { static OPEN = 1; readyState = 1; close() {}; send() {}; addEventListener() {}; removeEventListener() {} }
  const values = { window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, WebSocket: TestSocket, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  let lines = ['Unpacking openssl (3.5.4) ...']
  globalThis.fetch = (input) => {
    const url = String(input)
    if (url === '/api/system/packages') return Promise.resolve(Response.json({ supported: true, state: 'installing', message: 'Setting up', progress: 40, checked_at: 1, pending: [] }))
    if (url === '/api/system/packages/log') return Promise.resolve(Response.json({ lines, truncated: false, running: true }))
    return Promise.resolve(Response.json({}))
  }
  const { createRoot } = await import('react-dom/client')
  const { SystemPackages } = await import('./SystemPackages.tsx')
  const container = win.document.createElement('div')
  win.document.body.append(container)
  const root = createRoot(container)
  const wait = (ms: number) => act(async () => { await new Promise(resolve => setTimeout(resolve, ms)) })
  try {
    await act(async () => root.render(createElement(SystemPackages)))
    await wait(20)
    const details = container.querySelector('[data-testid="packages-live-output"]')!.parentElement as unknown as HTMLDetailsElement
    await act(async () => {
      details.open = false
      details.dispatchEvent(new win.Event('toggle') as unknown as Event)
    })
    const summary = () => details.querySelector('summary')!.textContent
    assert.match(summary()!, /Unpacking openssl/)
    lines = ['Unpacking openssl (3.5.4) ...', 'Setting up dkms (3.1.8) ...']
    await wait(1700)
    assert.match(summary()!, /Setting up dkms/, 'the closed summary follows the install')
  } finally {
    const { wsClient } = await import('../../../../lib/ws.ts')
    wsClient.disconnect()
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})

test('installing after an archive is off until it is turned on, and leaves the kernel to the button', async () => {
  const win = new Window({ url: 'http://localhost/settings?area=updates' })
  class TestSocket { static OPEN = 1; readyState = 1; close() {}; send() {}; addEventListener() {}; removeEventListener() {} }
  const values = { window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, WebSocket: TestSocket, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const saved: unknown[] = []
  globalThis.fetch = (input, init) => {
    const url = String(input)
    if (url === '/api/system/packages') return Promise.resolve(Response.json({ supported: true, state: 'restart_needed', message: '3 installed. Restart to finish.', progress: 100, checked_at: 1, pending: [] }))
    if (url.startsWith('/api/config/preference') && init?.method === 'PUT') saved.push(JSON.parse(String(init.body)))
    return Promise.resolve(Response.json({}))
  }
  resetConfigDraftForTests()
  const { createRoot } = await import('react-dom/client')
  const { SystemPackages } = await import('./SystemPackages.tsx')
  const container = win.document.createElement('div')
  win.document.body.append(container)
  const root = createRoot(container)
  const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 30)) })
  try {
    await act(async () => root.render(createElement(SystemPackages)))
    await settle()
    assert.match(container.textContent!, /Restart to finish/)
    assert.match(container.textContent!, /Kernel & firmware wait for the Install button/)
    const toggle = container.querySelector('[role="switch"]') as unknown as HTMLInputElement
    assert.equal(toggle.checked, false)
    await act(async () => toggle.click())
    await settle()
    assert.deepEqual(saved, [{ key: 'auto_install_os_packages', value: 'enabled' }])
  } finally {
    const { wsClient } = await import('../../../../lib/ws.ts')
    wsClient.disconnect()
    await act(async () => root.unmount())
    resetConfigDraftForTests()
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})

test('the page says what an install after an archive did, or why it waits', async () => {
  const win = new Window({ url: 'http://localhost/settings?area=updates' })
  class TestSocket { static OPEN = 1; readyState = 1; close() {}; send() {}; addEventListener() {}; removeEventListener() {} }
  const values = { window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, WebSocket: TestSocket, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const kernel = { name: 'linux-image-rpi-2712', from: '1', to: '2', boot: true }
  let automatic: unknown = { installed_at: Math.floor(Date.now() / 1000) - 7200, installed: 3, waits: null }
  globalThis.fetch = (input) => Promise.resolve(Response.json(String(input) === '/api/system/packages'
    ? { supported: true, state: 'idle', message: '', progress: 0, checked_at: 1, pending: [kernel], automatic } : {}))
  resetConfigDraftForTests()
  const { createRoot } = await import('react-dom/client')
  const { SystemPackages } = await import('./SystemPackages.tsx')
  const container = win.document.createElement('div')
  win.document.body.append(container)
  const root = createRoot(container)
  const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 30)) })
  try {
    await act(async () => root.render(createElement(SystemPackages)))
    await settle()
    assert.match(container.textContent!, /3 installed 2 h ago/)
    assert.match(container.textContent!, /1 kernel & firmware/)
    automatic = { installed_at: 0, installed: 0, waits: { restart: false, reason: 'Sentry Mode is not confirmed off' } }
    await act(async () => root.render(createElement(SystemPackages, { key: 'again' })))
    await settle()
    assert.match(container.textContent!, /The install waits for a later archive: Sentry Mode is not confirmed off/)
  } finally {
    const { wsClient } = await import('../../../../lib/ws.ts')
    wsClient.disconnect()
    await act(async () => root.unmount())
    resetConfigDraftForTests()
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})
