import { classify } from "@miser/classifier";
import { DEFAULT_CONFIG, type ClassifierConfig, type ComplexityTier } from "@miser/config";
import { EVAL_CASES, type EvalCase } from "./evals.ts";

const TIERS: ComplexityTier[] = ["trivial", "simple", "standard", "hard", "reasoning"];
const STRATEGIES = ["heuristic", "local_llm", "cloud_llm", "openrouter_auto", "hybrid"] as const;
type Strategy = (typeof STRATEGIES)[number];

interface Result {
  strategy: Strategy;
  id: string;
  category: string;
  expected: ComplexityTier;
  predicted?: ComplexityTier;
  confidence: number;
  stage: string;
  latencyMs: number;
  promptTokens: number;
  completionTokens: number;
  error?: string;
}

function arg(name: string): string | undefined {
  const index = process.argv.indexOf(name);
  if (index < 0) return undefined;
  const value = process.argv[index + 1];
  if (!value || value.startsWith("--")) throw new Error(`Missing value for ${name}`);
  return value;
}

function positiveInt(name: string, fallback: number): number {
  const value = Number(arg(name) ?? fallback);
  if (!Number.isSafeInteger(value) || value < 1) {
    throw new Error(`${name} must be a positive integer`);
  }
  return value;
}

const CLOUD_KEY = process.env.OPENAI_KEY || process.env.OPENAI_API_KEY || process.env.OPENROUTER_API_KEY || "";
const OPENROUTER_KEY = process.env.OPENROUTER_API_KEY || (CLOUD_KEY.startsWith("sk-or-") ? CLOUD_KEY : "");

function configFor(strategy: Strategy): ClassifierConfig {
  const base = structuredClone(DEFAULT_CONFIG.classifier);
  const localModel = arg("--local-model") ?? process.env.MISER_LOCAL_MODEL ?? "gemma4:26b";
  const localBaseUrl = arg("--local-url") ?? process.env.MISER_LOCAL_URL ?? "http://127.0.0.1:11434/v1";
  const auto = strategy === "openrouter_auto";
  const apiKey = auto ? OPENROUTER_KEY : CLOUD_KEY;
  const usesOpenRouter = apiKey.startsWith("sk-or-") || apiKey === process.env.OPENROUTER_API_KEY;
  const cloudModel = arg("--cloud-model") ?? process.env.MISER_CLOUD_MODEL ?? (usesOpenRouter ? "openai/gpt-4.1-mini" : "gpt-4.1-mini");
  const cloudBaseUrl = arg("--cloud-url") ?? process.env.MISER_CLOUD_URL ?? (usesOpenRouter ? "https://openrouter.ai/api/v1" : "https://api.openai.com/v1");

  return {
    ...base,
    mode: auto ? "cloud_llm" : strategy,
    local_llm: { enabled: true, model: localModel, base_url: localBaseUrl, timeout_ms: 120000 },
    cloud_llm: {
      enabled: true,
      model: auto ? "openrouter/auto" : cloudModel,
      base_url: auto ? "https://openrouter.ai/api/v1" : cloudBaseUrl,
      api_key: apiKey,
      timeout_ms: 120000,
    },
  };
}

function parseTokens(signals: string[]): { prompt: number; completion: number } {
  const match = signals.find((signal) => signal.startsWith("tokens:"))?.match(/tokens:(\d+)\+(\d+)/);
  return { prompt: Number(match?.[1] ?? 0), completion: Number(match?.[2] ?? 0) };
}

async function evaluate(strategy: Strategy, config: ClassifierConfig, test: EvalCase): Promise<Result> {
  const start = performance.now();
  try {
    const output = await classify(test.request, config);
    const tokens = parseTokens(output.signals);
    const failedLLM = output.stage === "default" && strategy !== "heuristic" && strategy !== "hybrid";
    return {
      strategy,
      id: test.id,
      category: test.category,
      expected: test.expected,
      predicted: failedLLM ? undefined : output.tier,
      confidence: output.confidence,
      stage: output.stage,
      latencyMs: performance.now() - start,
      promptTokens: tokens.prompt,
      completionTokens: tokens.completion,
    };
  } catch (error) {
    return {
      strategy,
      id: test.id,
      category: test.category,
      expected: test.expected,
      confidence: 0,
      stage: "error",
      latencyMs: performance.now() - start,
      promptTokens: 0,
      completionTokens: 0,
      error: error instanceof Error ? error.message : String(error),
    };
  }
}

async function mapConcurrent<T, R>(items: T[], concurrency: number, fn: (item: T) => Promise<R>): Promise<R[]> {
  const results = new Array<R>(items.length);
  let next = 0;
  async function worker(): Promise<void> {
    while (next < items.length) {
      const index = next++;
      results[index] = await fn(items[index]);
      process.stdout.write(".");
    }
  }
  await Promise.all(Array.from({ length: Math.min(concurrency, items.length) }, worker));
  return results;
}

function percentile(values: number[], p: number): number {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))];
}

function summarize(strategy: Strategy, results: Result[]): void {
  const valid = results.filter((result) => result.predicted && !result.error);
  const exact = valid.filter((result) => result.predicted === result.expected).length;
  const adjacent = valid.filter((result) => Math.abs(TIERS.indexOf(result.predicted!) - TIERS.indexOf(result.expected)) <= 1).length;
  const latencies = valid.map((result) => result.latencyMs);
  const totalPromptTokens = valid.reduce((sum, result) => sum + result.promptTokens, 0);
  const totalCompletionTokens = valid.reduce((sum, result) => sum + result.completionTokens, 0);

  console.log(`\n\n${strategy}`);
  console.log("=".repeat(strategy.length));
  console.log(`Cases: ${results.length} | Successful: ${valid.length} | Failures: ${results.length - valid.length}`);
  console.log(`Exact accuracy: ${(exact / results.length * 100).toFixed(1)}% (${exact}/${results.length})`);
  console.log(`Adjacent accuracy: ${(adjacent / results.length * 100).toFixed(1)}% (${adjacent}/${results.length})`);
  console.log(`Latency: mean ${(latencies.reduce((a, b) => a + b, 0) / Math.max(1, latencies.length)).toFixed(1)}ms | p50 ${percentile(latencies, 0.5).toFixed(1)}ms | p95 ${percentile(latencies, 0.95).toFixed(1)}ms`);
  console.log(`Classifier tokens: ${totalPromptTokens} input + ${totalCompletionTokens} output`);

  console.log("\nPer-tier exact accuracy:");
  for (const tier of TIERS) {
    const tierResults = results.filter((result) => result.expected === tier);
    const correct = tierResults.filter((result) => result.predicted === tier).length;
    const accuracy = tierResults.length ? `${(correct / tierResults.length * 100).toFixed(1)}%` : "n/a";
    console.log(`  ${tier.padEnd(10)} ${accuracy.padStart(6)} (${correct}/${tierResults.length})`);
  }

  console.log("\nConfusion matrix (expected rows, predicted columns):");
  console.log(`  ${"".padEnd(11)}${TIERS.map((tier) => tier.slice(0, 4).padStart(6)).join("")}`);
  for (const expected of TIERS) {
    const row = TIERS.map((predicted) => results.filter((result) => result.expected === expected && result.predicted === predicted).length);
    console.log(`  ${expected.padEnd(11)}${row.map((count) => String(count).padStart(6)).join("")}`);
  }

  const errors = results.filter((result) => result.predicted !== result.expected);
  console.log(`\nMisclassified (${errors.length}):`);
  for (const result of errors) {
    console.log(`  ${result.id} [${result.category}] expected=${result.expected} predicted=${result.predicted ?? "FAIL"} stage=${result.stage}${result.error ? ` error=${result.error}` : ""}`);
  }
}

async function main(): Promise<void> {
  const selected = (arg("--strategies") ?? STRATEGIES.join(",")).split(",").map((name) => {
    const strategy = STRATEGIES.find((value) => value === name.trim());
    if (!strategy) throw new Error(`--strategies must use ${STRATEGIES.join(", ")}`);
    return strategy;
  });
  const limit = positiveInt("--limit", EVAL_CASES.length);
  const concurrency = positiveInt("--concurrency", 1);
  const cases = EVAL_CASES.slice(0, limit);
  const runnable = selected.filter((strategy) => {
    if (strategy === "cloud_llm" && !CLOUD_KEY) {
      console.log("Skipping cloud_llm: no cloud API key is set");
      return false;
    }
    if (strategy === "openrouter_auto" && !OPENROUTER_KEY) {
      console.log("Skipping openrouter_auto: no OpenRouter API key is set");
      return false;
    }
    return true;
  });

  if (!runnable.length) throw new Error("No selected strategy can run");
  console.log(`Evaluating ${cases.length} cases across: ${runnable.join(", ")}`);
  console.log(`Concurrency: ${concurrency}`);

  for (const strategy of runnable) {
    process.stdout.write(`\n${strategy} `);
    const config = configFor(strategy);
    const results = await mapConcurrent(cases, concurrency, (test) => evaluate(strategy, config, test));
    summarize(strategy, results);
  }
}

await main();
