/// <reference types="node" />
import assert from "node:assert/strict"
import { bytes } from "./format.ts"
import { addresses, changes, GIB, provisioningSite, supportsTerminal, terminalControl, trafficCorrection } from "./api.ts"

assert.deepEqual(changes({ public: true, price: 5 }, { price: 20 }), { price: 20 })
assert.deepEqual(changes({ total_rx: "100", month_tx: "2" }, { total_rx: "100", month_tx: "3" }), { month_tx: "3" })
assert.deepEqual(changes({ expires_at: "2030-01-01" as string | null }, { expires_at: null }), { expires_at: null })
assert.equal(provisioningSite("https://monitor.example.com:8443/"), "https://monitor.example.com:8443")
assert.equal(supportsTerminal("1.1.0"), true)
assert.equal(supportsTerminal("v1.2.3"), true)
assert.equal(supportsTerminal("1.0.9"), false)
assert.equal(supportsTerminal(""), false)
for (const site of ["http://monitor.example.com", "https://127.0.0.1", "https://[::1]", "https://2130706433", "https://0x7f000001", "https://localhost", "https://user@monitor.example.com", "https://monitor.example.com/path"]) {
  assert.equal(provisioningSite(site), "", site)
}
// An emptied traffic field means the counter is not to be corrected. Sent as 0
// it would clear a lifetime total, which must never decrease.
const shown = { total_rx: "1.5", total_tx: "2", month_rx: "0.25", month_tx: "1" }
assert.deepEqual(trafficCorrection(shown, { ...shown, total_rx: "" }), {})
assert.deepEqual(trafficCorrection(shown, { ...shown, total_rx: "   " }), {})
assert.deepEqual(trafficCorrection(shown, { ...shown, total_rx: "0" }), { total_rx: 0 })
assert.deepEqual(trafficCorrection(shown, { ...shown, total_tx: "3" }), { total_tx: 3 * GIB })
assert.deepEqual(trafficCorrection(shown, shown), {})
assert.equal(bytes(1_000_000_000, 2, 1000), "1.00 GB")
assert.equal(bytes(1_073_741_824), "1.00 GB")
assert.deepEqual(trafficCorrection(shown, { ...shown, total_tx: "3" }, 1000), { total_tx: 3_000_000_000 })
// NAT: the public address the connection arrived from leads the private interface.
assert.deepEqual(addresses({ ip: "203.0.113.7", ipv4: "10.10.2.250", ipv6: "2001:db8::1" }), ["203.0.113.7", "10.10.2.250", "2001:db8::1"])
assert.deepEqual(addresses({ ip: "203.0.113.7", ipv4: "100.64.0.9" }), ["203.0.113.7", "100.64.0.9"])
// Hub on the same network, or on the same machine: the connection says nothing more.
assert.deepEqual(addresses({ ip: "192.168.1.2", ipv4: "192.168.1.5" }), ["192.168.1.5"])
assert.deepEqual(addresses({ ip: "127.0.0.1", ipv4: "172.16.0.5" }), ["172.16.0.5"])
// A public interface, or a connection over IPv6, stays as reported.
assert.deepEqual(addresses({ ip: "198.51.100.1", ipv4: "203.0.113.7" }), ["203.0.113.7"])
assert.deepEqual(addresses({ ip: "2001:db8::2", ipv4: "10.0.0.2", ipv6: "2001:db8::2" }), ["10.0.0.2", "2001:db8::2"])
assert.deepEqual(addresses({ ip: "203.0.113.7" }), ["203.0.113.7"])
// Without a recorded connection the list holds only what the agent reported.
assert.deepEqual(addresses({ ipv4: "10.0.0.2" }), ["10.0.0.2"])
assert.deepEqual(addresses({}), [])
console.log("partial edits, traffic corrections, provisioning and address checks passed")

const { api } = await import("./api.ts")
const originalFetch = globalThis.fetch
try {
  let calls = 0
  globalThis.fetch = async (_url, init) => {
    calls++
    assert.equal(new Headers(init?.headers).get("x-fixture"), "preserved")
    return new Response(JSON.stringify({ ok: true }), { headers: { "content-type": "application/json" } })
  }
  assert.deepEqual(await api("/fixture", { headers: new Headers({ "x-fixture": "preserved" }) }), { ok: true })
  globalThis.fetch = (_url, init) => new Promise((_resolve, reject) => {
    const abort = () => reject(new DOMException("aborted", "AbortError"))
    if (init?.signal?.aborted) abort(); else init?.signal?.addEventListener("abort", abort, { once: true })
  })
  await assert.rejects(api("/timeout", { method: "POST", body: "{}" }, 5), /请求超时/)
  const controller = new AbortController()
  const request = api("/cancel", { signal: controller.signal })
  controller.abort()
  await assert.rejects(request, /aborted/)
  assert.equal(calls, 1)
} finally { globalThis.fetch = originalFetch }
console.log("request deadline, cancellation and Headers compatibility passed")

const onlineAgent = { online: true, agent_version: "1.2.1", terminal_enabled: true, terminal_capable: true }
assert.equal(terminalControl({ ...onlineAgent, terminal_reason: "plaintext" }).disabled, true)
assert.equal(terminalControl({ ...onlineAgent, terminal_reason: "available" }).disabled, false)
assert.equal(terminalControl({ ...onlineAgent, online: false }).text, "节点离线")
assert.equal(terminalControl({ ...onlineAgent, terminal_enabled: false }).text, "管理员已禁用终端")
assert.equal(terminalControl({ ...onlineAgent, terminal_reason: "policy" }).text, "Agent 已禁用终端")
assert.match(terminalControl(onlineAgent).text, /未报告/)
