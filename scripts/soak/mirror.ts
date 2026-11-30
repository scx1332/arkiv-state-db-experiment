// Mirror-shaped write traffic for a test node that holds the Sourcify dataset
// (docs/state-write-volume.md, "State layout 3"). It sends transactions: never point it at a
// chain that matters.
//
//   bun mirror.ts templates   read TEMPLATES real contract entities (keys from KEYS) into TEMPLATE_FILE
//   bun mirror.ts write       for DURATION_S seconds send one transaction per PERIOD_MS creating
//                             PER_BLOCK contracts shaped like the templates
//
// A created contract copies a random template's shared attributes (chain, compiler, language,
// match, optimizer, name, deployer, compilation), so it lands in the same large posting lists a
// newly verified contract does, and gets its own address, match id, block number, code hashes
// and time. With probability COMPANION a second record with one indexed hash and COMPANION_BYTES
// of content follows it (the compilation, source or code record a new contract usually brings).
// Env: RPC_URL, PRIVATE_KEY, KEYS, TEMPLATE_FILE, TEMPLATES (300), PER_BLOCK (2), PERIOD_MS (2000),
//      DURATION_S, COMPANION (0.8), COMPANION_BYTES (4500), LIFETIME_BLOCKS (2000000)
import { createPublicClient, createWalletClient, ExpirationTime } from "@arkiv-network/sdk"
import { localhost } from "@arkiv-network/sdk/chains"
import { addr, bool, bytes, defineSchema, i32, key, str, u64 } from "@arkiv-network/sdk/schema"
import { defineChain, type Hex, http } from "viem"
import { privateKeyToAccount } from "viem/accounts"

const env = (name: string, fallback?: string) => {
  const value = process.env[name] ?? fallback
  if (value === undefined) throw new Error(`${name} is not set`)
  return value
}
const num = (name: string, fallback: number) => Number(process.env[name] ?? fallback)
const mode = process.argv[2]
const url = env("RPC_URL")
const id = await createPublicClient({ chain: localhost, transport: http(url) }).getChainId()
const chain = defineChain({
  id,
  name: "mirror",
  nativeCurrency: { decimals: 18, name: "GLM", symbol: "GLM" },
  rpcUrls: { default: { http: [url] } },
})
const pub = createPublicClient({ chain, transport: http(), pollingInterval: 100 })
const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))
const emit = (line: Record<string, unknown>) => console.log(JSON.stringify({ t: +(Date.now() / 1000).toFixed(3), ...line }))

type Template = Record<string, { type?: string; value: unknown }>

if (mode === "templates") {
  const keys: Hex[] = JSON.parse(await Bun.file(env("KEYS")).text())
  const want = num("TEMPLATES", 300)
  const out: Template[] = []
  const step = Math.max(1, Math.floor(keys.length / want))
  for (let i = 0; i < keys.length && out.length < want; i += step) {
    const e = await pub.getEntity(keys[i]!)
    if (!e) continue
    const attributes = (e as unknown as { $attributes: Template }).$attributes
    if (attributes.chainid === undefined || attributes.matchid === undefined) continue
    out.push(attributes)
  }
  const json = JSON.stringify(out, (_, v) => (typeof v === "bigint" ? `${v}n` : v instanceof Uint8Array ? `0x${Buffer.from(v).toString("hex")}` : v))
  await Bun.write(env("TEMPLATE_FILE"), json)
  emit({ templates: out.length, bytes: json.length })
  process.exit(0)
}

// The contract attributes of the Sourcify format; the SDK reads and writes its 32-byte hashes
// as keys.
const Contract = defineSchema("sourcify.v4.contract", {
  abihash: key().indexed(),
  address: addr().indexed(),
  blocknumber: u64().indexed(),
  chainid: u64().indexed(),
  compilationhash: key().indexed(),
  compilationref: key(),
  compilerversion: str().indexed(),
  creationcodehash: key().indexed(),
  creationcoderef: key(),
  data: bytes(),
  deployer: addr().indexed(),
  evmversion: str().indexed(),
  isproxy: bool().indexed(),
  language: str().indexed(),
  match: str().indexed(),
  matchid: u64().indexed(),
  name: str().indexed(),
  optimizer: bool().indexed(),
  optimizerruns: i32().indexed(),
  runtimecodehash: key().indexed(),
  runtimecoderef: key(),
  verifiedat: u64().indexed(),
  viair: bool().indexed(),
})
const Companion = defineSchema("sourcify.v4.source", {
  hash: key().indexed(),
  content: bytes(),
})

if (mode !== "write") throw new Error(`unknown mode ${mode}`)
const account = privateKeyToAccount(env("PRIVATE_KEY").trim() as Hex)
const wallet = createWalletClient({ chain, transport: http(), pollingInterval: 100, account })
const templates: Template[] = JSON.parse(await Bun.file(env("TEMPLATE_FILE")).text())
const PER_BLOCK = num("PER_BLOCK", 2)
const PERIOD = num("PERIOD_MS", 2000)
const COMPANION = num("COMPANION", 0.8)
const COMPANION_BYTES = num("COMPANION_BYTES", 4500)
const LIFETIME = num("LIFETIME_BLOCKS", 2_000_000)
const deadline = performance.now() + num("DURATION_S", 60) * 1000

const random = (n: number) => crypto.getRandomValues(new Uint8Array(n))
const hex = (b: Uint8Array) => `0x${Buffer.from(b).toString("hex")}` as Hex
const big = (v: unknown) => BigInt(typeof v === "string" && v.endsWith("n") ? v.slice(0, -1) : (v as string | number | bigint))
const unhex = (v: unknown) => (typeof v === "string" ? new Uint8Array(Buffer.from(v.replace(/^0x/, ""), "hex")) : (v as Uint8Array))
let matchid = 60_000_000n + BigInt(Math.floor(Date.now() / 1000) % 1_000_000) * 1000n
const contract = () => {
  const a = templates[Math.floor(Math.random() * templates.length)]!
  const text = (name: string, fallback: string) => String(a[name]?.value ?? fallback)
  const flag = (name: string) => a[name]?.value === true || String(a[name]?.value).toLowerCase() === "true"
  return {
    abihash: key(String(a.abihash?.value ?? hex(random(32))) as Hex),
    address: addr(hex(random(20))),
    blocknumber: u64(big(a.blocknumber?.value ?? 0) + BigInt(Math.floor(Math.random() * 1000))),
    chainid: u64(big(a.chainid!.value)),
    compilationhash: key(String(a.compilationhash?.value ?? hex(random(32))) as Hex),
    compilationref: key(String(a.compilationref?.value ?? hex(random(32))) as Hex),
    compilerversion: text("compilerversion", "0.8.20"),
    creationcodehash: key(hex(random(32))),
    creationcoderef: key(hex(random(32))),
    data: unhex(a.data?.value ?? hex(random(600))),
    deployer: addr(String(a.deployer?.value ?? hex(random(20))) as Hex),
    evmversion: text("evmversion", "paris"),
    isproxy: flag("isproxy"),
    language: text("language", "Solidity"),
    match: text("match", "match"),
    matchid: u64(matchid++),
    name: text("name", "Contract"),
    optimizer: flag("optimizer"),
    optimizerruns: i32(Number(a.optimizerruns?.value ?? 200)),
    runtimecodehash: key(hex(random(32))),
    runtimecoderef: key(hex(random(32))),
    verifiedat: u64(BigInt(Math.floor(Date.now() / 1000))),
    viair: flag("viair"),
  }
}

let nonce = await pub.getTransactionCount({ address: account.address, blockTag: "pending" })
let sent = 0
let records = 0
let failed = 0
const pending: Promise<void>[] = []
let last = performance.now()
while (performance.now() < deadline) {
  const creates: { schema: unknown; values: unknown; expiration: unknown }[] = []
  for (let i = 0; i < PER_BLOCK; i++) {
    creates.push({ schema: Contract, values: contract(), expiration: ExpirationTime.fromBlocks(LIFETIME) })
    if (Math.random() < COMPANION) {
      creates.push({
        schema: Companion,
        values: { hash: key(hex(random(32))), content: random(COMPANION_BYTES) },
        expiration: ExpirationTime.fromBlocks(LIFETIME),
      })
    }
  }
  const mine = nonce++
  const count = creates.length
  pending.push(
    (async () => {
      const res = await wallet.executeBatch({ creates } as Parameters<typeof wallet.executeBatch>[0], { nonce: mine })
      const receipt = await pub.waitForTransactionReceipt({ hash: res.txHash, pollingInterval: 100 })
      if (receipt.status !== "success") throw new Error(`transaction ${res.txHash} (nonce ${mine}) reverted`)
      sent++
      records += count
    })().catch((error) => {
      failed++
      console.error(String(error).slice(0, 400))
    }),
  )
  if (failed > 5) break
  if (performance.now() - last >= 60_000) {
    emit({ transactions: sent, records, failed, head: Number(await pub.getBlockNumber()) })
    last = performance.now()
  }
  await sleep(PERIOD)
}
await Promise.all(pending)
emit({ done: true, transactions: sent, records, failed, head: Number(await pub.getBlockNumber()) })
process.exit(failed > 0 ? 1 : 0)
