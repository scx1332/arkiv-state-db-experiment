// Read timings on a node that holds the Sourcify dataset (read-only): each read once, then
// READS times; one JSON line per read with the row count, the first time and the p50 and p95.
//   RPC_URL=... KEYS=contract-keys.json READS=20 bun sourcify-reads.ts
// KEYS is a JSON list of contract keys of the chain.
import { createPublicClient } from "@arkiv-network/sdk"
import { and, eq, gte, lt } from "@arkiv-network/sdk/query"
import { bool, defineSchema, str, u64 } from "@arkiv-network/sdk/schema"
import { localhost } from "@arkiv-network/sdk/chains"
import { defineChain, type Hex, http } from "viem"
const url = process.env.RPC_URL!
const id = await createPublicClient({ chain: localhost, transport: http(url) }).getChainId()
const chain = defineChain({ id, name: "sourcify", nativeCurrency: { decimals: 18, name: "GLM", symbol: "GLM" }, rpcUrls: { default: { http: [url] } } })
const pub = createPublicClient({ chain, transport: http() })
const keys: Hex[] = JSON.parse(await Bun.file(process.env.KEYS!).text())
const READS = Number(process.env.READS ?? 30)
const Contract = defineSchema("sourcify.v4.contract", {
  verifiedat: u64().indexed(), match: str().indexed(), matchid: u64().indexed(), chainid: u64().indexed(),
  language: str().indexed(), evmversion: str().indexed(), compilerversion: str().indexed(), optimizer: bool().indexed(),
})
const count = (...where: unknown[]) => async () => Number(await (pub.count().from(Contract) as any).where(...where).fetch())
const page = (...where: unknown[]) => async () => (await (pub.select("*").from(Contract) as any).where(...where).limit(100).fetch()).entities.length
const reads: Record<string, (i: number) => Promise<number>> = {
  "one contract by key": async (i) => ((await pub.getEntity(keys[(i * 7919) % keys.length]!)) ? 1 : 0),
  "count: language = Vyper": count(eq("language", str("Vyper"))),
  "count: language = Solidity AND match = match": count(eq("language", str("Solidity")), eq("match", str("match"))),
  "count: evmversion = paris AND optimizer = true": count(eq("evmversion", str("paris")), eq("optimizer", bool(true))),
  "count: language = Vyper AND evmversion = paris": count(eq("language", str("Vyper")), eq("evmversion", str("paris"))),
  "count: compilerversion = 0.8.17 AND match = exact_match": count(eq("compilerversion", str("0.8.17+commit.8df45f5f")), eq("match", str("exact_match"))),
  "page of 100: language = Vyper": page(eq("language", str("Vyper"))),
  "page of 100: evmversion = paris AND optimizer = true": page(eq("evmversion", str("paris")), eq("optimizer", bool(true))),
  "count: matchid in a window of 50,000": async (i) => {
    const lo = BigInt(1_000_000 + ((i * 7_919_993) % 58_000_000))
    return Number(await (pub.count().from(Contract) as any).where(gte("matchid", u64(lo)), lt("matchid", u64(lo + 50_000n))).fetch())
  },
  "count: matchid in a window of 5,000,000": async (i) => {
    const lo = BigInt(1_000_000 + ((i * 7_919_993) % 50_000_000))
    return Number(await (pub.count().from(Contract) as any).where(gte("matchid", u64(lo)), lt("matchid", u64(lo + 5_000_000n))).fetch())
  },
  "count: language = Vyper AND matchid window of 5,000,000": async (i) => {
    const lo = BigInt(1_000_000 + ((i * 7_919_993) % 50_000_000))
    return Number(await (pub.count().from(Contract) as any).where(eq("language", str("Vyper")), gte("matchid", u64(lo)), lt("matchid", u64(lo + 5_000_000n))).fetch())
  },
}
const pct = (xs: number[], p: number) => [...xs].sort((a, b) => a - b)[Math.min(xs.length - 1, Math.floor((p / 100) * xs.length))]!
for (const [name, run] of Object.entries(reads)) {
  try {
    const t0 = performance.now()
    const rows = await run(0)
    const first = performance.now() - t0
    const lat: number[] = []
    for (let i = 1; i <= READS; i++) {
      const t = performance.now()
      await run(i)
      lat.push(performance.now() - t)
    }
    console.log(JSON.stringify({ name, rows, firstMs: +first.toFixed(1), p50Ms: +pct(lat, 50).toFixed(2), p95Ms: +pct(lat, 95).toFixed(2) }))
  } catch (error) {
    console.log(JSON.stringify({ name, error: String((error as Error)?.message ?? error).split("\n")[0]!.slice(0, 160) }))
  }
}
