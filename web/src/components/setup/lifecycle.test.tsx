import assert from 'node:assert/strict'
import test from 'node:test'
import { act, createElement, StrictMode } from 'react'
import { Window } from 'happy-dom'

async function setup() {
  const win = new Window({ url: 'http://localhost/' })
  const values = { window: win, document: win.document, navigator: win.navigator, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const { createRoot } = await import('react-dom/client')
  const container = win.document.createElement('div')
  win.document.body.append(container)
  const root = createRoot(container)
  return { win, root, container, async cleanup() {
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  } }
}

test('storage discovery ignores StrictMode stale reads and keeps the configured drive on failure without saving', async () => {
  const dom = await setup()
  const { StorageStep } = await import('./steps/StorageStep.tsx')
  const reads: { signal: AbortSignal; resolve: (response: Response) => void }[] = []
  const writes: unknown[] = []
  globalThis.fetch = (input, init) => new Promise(resolve => {
    assert.equal(init?.method, undefined)
    // The data partition's size (for the 24-hour option) isn't what this test is about.
    if (String(input) === '/api/backingfiles/free-space') return resolve(Response.json({ mounted: false, total_bytes: 0 }))
    reads.push({ signal: init?.signal as AbortSignal, resolve })
  })
  try {
    await act(async () => dom.root.render(createElement(StrictMode, {}, createElement(StorageStep, {
      data: { DATA_DRIVE: '/dev/sda', CAM_SIZE: '40G' }, onChange: (...args) => writes.push(args), onBatchChange: (...args) => writes.push(args),
    }))))
    assert.equal(reads.length, 2)
    assert.equal(reads[0].signal.aborted, true)
    await act(async () => reads[1].resolve(Response.json([{ path: '/dev/sda', name: 'Current SSD', size_gb: '1000', model: 'Test' }])))
    await act(async () => reads[0].resolve(Response.json([{ path: '/dev/sda', name: 'Stale SSD', size_gb: '1000', model: 'Test' }])))
    assert.match(dom.container.textContent, /Current SSD/)
    assert.doesNotMatch(dom.container.textContent, /Stale SSD/)
    const refresh = [...dom.container.querySelectorAll('button')].find(button => button.textContent === 'Refresh')!
    await act(async () => refresh.click())
    await act(async () => reads[2].resolve(new Response('', { status: 503 })))
    assert.match(dom.container.querySelector('[role="alert"]')!.textContent, /Could not read storage devices/)
    assert.match(dom.container.textContent, /Current SSD/)
    assert.equal(refresh.disabled, false)
    assert.deepEqual(writes, [])
  } finally { await dom.cleanup() }
})

test('backup discovery starts only on request and a failed read remains retryable instead of claiming no backups', async () => {
  const dom = await setup()
  const { WelcomeStep } = await import('./steps/WelcomeStep.tsx')
  const reads: { signal: AbortSignal; resolve: (response: Response) => void }[] = []
  const writes: unknown[] = []
  globalThis.fetch = (_input, init) => new Promise(resolve => {
    assert.equal(init?.method, undefined)
    reads.push({ signal: init?.signal as AbortSignal, resolve })
  })
  const button = (label: string) => [...dom.container.querySelectorAll('button')].find(item => item.textContent.trim() === label)!
  try {
    await act(async () => dom.root.render(createElement(StrictMode, {}, createElement(WelcomeStep, {
      data: {}, onChange: (...args) => writes.push(args), onBatchChange: (...args) => writes.push(args),
    }))))
    assert.equal(reads.length, 0)
    await act(async () => button('Restore from backup').click())
    await act(async () => dom.container.querySelector<HTMLButtonElement>('[aria-label="Close backup list"]')!.click())
    assert.equal(reads[0].signal.aborted, true)
    await act(async () => button('Restore from backup').click())
    await act(async () => reads[1].resolve(new Response('', { status: 503 })))
    await act(async () => reads[0].resolve(Response.json([])))
    assert.match(dom.container.querySelector('[role="alert"]')!.textContent, /Could not load backups/)
    assert.doesNotMatch(dom.container.textContent, /No backups found/)
    assert.ok(button('Upload backup file from your computer'))
    await act(async () => button('Retry').click())
    assert.match(dom.container.textContent, /Scanning for backups/)
    await act(async () => reads[2].resolve(Response.json([])))
    assert.equal(dom.container.querySelector('[role="alert"]'), null)
    assert.match(dom.container.textContent, /No backups found/)
    assert.deepEqual(writes, [])
  } finally { await dom.cleanup() }
})

test('size inputs derive changed props without saving and preserve the focused draft until blur', async () => {
  const dom = await setup()
  const { SizeInput } = await import('./SizeInput.tsx')
  const writes: unknown[] = []
  const render = (value: string) => dom.root.render(createElement(StrictMode, {}, createElement(SizeInput, {
    label: 'Music', field: 'MUSIC_SIZE', data: { MUSIC_SIZE: value }, defaultVal: '', hint: '', onChange: (...args) => writes.push(args),
  })))
  try {
    await act(async () => render('128M'))
    const input = dom.container.querySelector('input')!
    assert.equal(input.value, '128')
    assert.match(dom.container.querySelector('[aria-label="Music units"]')!.textContent, /MB/)
    await act(async () => render('2G'))
    assert.equal(input.value, '2')
    assert.match(dom.container.querySelector('[aria-label="Music units"]')!.textContent, /GB/)
    await act(async () => input.focus())
    await act(async () => {
      Object.getOwnPropertyDescriptor(dom.win.HTMLInputElement.prototype, 'value')!.set!.call(input, '7')
      input.dispatchEvent(new dom.win.Event('input', { bubbles: true }))
    })
    await act(async () => render('3G'))
    assert.equal(input.value, '7', 'external refresh must not erase the active draft')
    assert.deepEqual(writes, [], 'render, focus and typing must not commit the setting')
    await act(async () => input.blur())
    assert.deepEqual(writes, [['MUSIC_SIZE', '7G']])
    await act(async () => render('64M'))
    await act(async () => render(''))
    assert.match(dom.container.querySelector('[aria-label="Music units"]')!.textContent, /MB/, 'clearing an optional size retains the chosen units')
  } finally { await dom.cleanup() }
})

test('the 24-hour recording option is offered on a large data drive and sets the size and exFAT', async () => {
  const dom = await setup()
  const { StorageStep } = await import('./steps/StorageStep.tsx')
  const devices = [
    { path: '/dev/sda', name: '2 TB SSD', size_gb: '1863', model: 'Test' },
    { path: '/dev/sdb', name: '1 TB SSD', size_gb: '931', model: 'Test' },
  ]
  globalThis.fetch = async (input) => String(input) === '/api/system/block-devices'
    ? Response.json(devices)
    : Response.json({ mounted: false, total_bytes: 0 })
  const writes: [string, string][] = []
  const render = (data: Record<string, string>) => act(async () => dom.root.render(createElement(StorageStep, {
    data, onChange: (key: string, value: string) => writes.push([key, value]), onBatchChange: () => {},
  })))
  const option = () => [...dom.container.querySelectorAll('label')].find(label => label.textContent?.includes('24-hour recording'))
  try {
    await render({ DATA_DRIVE: '/dev/sdb', CAM_SIZE: '40G', USE_EXFAT: 'false' })
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)) })
    assert.equal(option(), undefined, 'not offered on a 1 TB drive')

    await render({ DATA_DRIVE: '/dev/sda', CAM_SIZE: '40G', USE_EXFAT: 'false' })
    assert.ok(option(), 'offered on a 2 TB drive')
    const box = option()!.querySelector('input')!
    assert.equal(box.checked, false)
    await act(async () => box.click())
    assert.deepEqual(writes, [['CAM_SIZE', '1100G'], ['USE_EXFAT', 'true']])

    await render({ DATA_DRIVE: '/dev/sda', CAM_SIZE: '1100G', USE_EXFAT: 'true' })
    assert.equal(option()!.querySelector('input')!.checked, true)
    const text = dom.container.textContent ?? ''
    assert.doesNotMatch(text, /We recommend 40-60 GB/, 'no amber warning for a 24-hour size')
    assert.match(text, /24-hour recording: on a drive this size the car keeps up to 24 hours/)
    assert.match(text, /1100 GB/)

    writes.length = 0
    await act(async () => option()!.querySelector('input')!.click())
    assert.deepEqual(writes, [['CAM_SIZE', '40G']], 'unchecking restores the size from before')
  } finally { await dom.cleanup() }
})

test('a failed setup says where it stopped, without a spinner, and reads the log once', async () => {
  const dom = await setup()
  const { MemoryRouter } = await import('react-router-dom')
  const { SetupProgress } = await import('./SetupProgress.tsx')
  let logReads = 0
  globalThis.fetch = async (input) => {
    const url = String(input)
    if (url.includes('phases')) return Response.json({ phases: [{ id: 'a', label: 'Checking settings' }, { id: 'c', label: 'Configuring archive' }] })
    if (url.includes('log')) { logReads += 1; return new Response('one\ntwo') }
    return Response.json({})
  }
  try {
    await act(async () => dom.root.render(createElement(MemoryRouter, {}, createElement(SetupProgress, { phase: 'error' }))))
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 3500)) })
    assert.match(dom.container.textContent, /Stopped at: Configuring archive/)
    assert.equal(dom.container.querySelector('.animate-spin'), null)
    assert.ok(logReads <= 1, `read ${logReads} times`)
  } finally { await dom.cleanup() }
})
