import { Hono } from "hono";
import { RoutingEngine } from "@miser/router";
import type { ClassifiableRequest } from "@miser/classifier";
import type { MiserConfig } from "@miser/config";

export function createServer(config: MiserConfig): Hono {
  const app = new Hono();
  const engine = new RoutingEngine(config);

  app.use("*", async (c, next) => {
    c.header("X-Miser-Version", "0.1.0");
    await next();
  });

  if (config.server.api_key) {
    app.use("/v1/*", async (c, next) => {
      const auth = c.req.header("Authorization");
      if (!auth || auth !== `Bearer ${config.server.api_key}`) {
        return c.json({ error: "Unauthorized" }, 401);
      }
      await next();
    });
  }

  app.get("/v1/models", async (c) => {
    const models = await engine.listModels();
    return c.json(models);
  });

  app.post("/v1/chat/completions", async (c) => {
    let json: unknown;
    try {
      json = await c.req.json();
    } catch {
      return c.json({ error: "Invalid JSON body" }, 400);
    }
    if (!json || typeof json !== "object" || Array.isArray(json)) {
      return c.json({ error: "Expected a JSON object" }, 400);
    }
    const body = json as Record<string, unknown>;
    const messages = body.messages;
    if (!Array.isArray(messages) || messages.some((message) =>
      !message || typeof message.role !== "string" ||
      ((message.role === "user" || message.role === "system") &&
        typeof message.content !== "string" && !Array.isArray(message.content))
    )) {
      return c.json({ error: "Invalid messages field" }, 400);
    }
    if (body.tools !== undefined && !Array.isArray(body.tools)) {
      return c.json({ error: "Invalid tools field" }, 400);
    }

    const isStreaming = body.stream === true;

    const route = await engine.route({
      messages: messages as ClassifiableRequest["messages"],
      tools: body.tools as unknown[] | undefined,
      tool_choice: body.tool_choice,
      response_format: body.response_format as { type?: string } | undefined,
      max_tokens: body.max_tokens as number | undefined,
      temperature: body.temperature as number | undefined,
      model: body.model as string | undefined,
      stream: isStreaming,
    });

    const result = await route.forward();
    const upstream = result.response;

    const headers = new Headers({
      "X-Miser-Tier": route.tier,
      "X-Miser-Model": route.model,
      "X-Miser-Stage": route.classification.stage,
      "X-Miser-Confidence": route.classification.confidence.toFixed(3),
      "X-Miser-Signals": route.classification.signals.join("; ").replace(/[^\x20-\x7e]/g, " "),
    });
    for (const name of ["content-type", "cache-control", "retry-after"]) {
      const value = upstream.headers.get(name);
      if (value !== null) headers.set(name, value);
    }
    return new Response(upstream.body, { status: upstream.status, headers });
  });

  app.get("/health", (c) => {
    return c.json({ status: "ok", version: "0.1.0" });
  });

  app.get("/stats", (c) => {
    const cacheStats = engine.getCache().stats();
    return c.json({
      cache: cacheStats,
      tiers: engine.getTierOrder(),
    });
  });

  return app;
}
