// What a log call becomes on the wire.
//
// These assert on bytes a decoder in testkit/ read back, not on the
// objects this package built, because the two agreeing proves nothing.
// The attribute contract in docs/ANOMALY-ATTRIBUTES.md is normative for
// another lane's detection code, so it is pinned here key by key, not
// just described.
import assert from "node:assert/strict";
import test from "node:test";

import { ANOMALY_CLASS, ANOMALY_HELD, ANOMALY_NAME, ANOMALY_VALUE, ORIGINAL_FORMAT, init } from "../dist/esm/index.js";
import { OtlpCollector } from "../testkit/otlp-collector.mjs";

async function withCollector(fn, options = {}) {
  const collector = await OtlpCollector.start();
  const client = init({
    service: "checkout",
    endpoint: collector.url,
    instrumentations: false,
    traces: false,
    flushIntervalMs: 5,
    flushOnExit: false,
    onWarn: () => {},
    ...options,
  });
  try {
    await fn(client, collector);
    assert.deepEqual(collector.errors, [], "the collector must decode every export");
  } finally {
    await client.shutdown();
    await collector.stop();
  }
}

test("a template travels beside its rendered message, so logpress stores it once", async () => {
  await withCollector(async (client, collector) => {
    client.log.info("user {userId} paid {amountCents}", { userId: 42, amountCents: 1999 });
    await client.flush();

    const [record] = collector.logs;
    assert.equal(record.body, "user 42 paid 1999", "the rendered message, for any collector");
    assert.equal(
      record.attributes[ORIGINAL_FORMAT],
      "user {userId} paid {amountCents}",
      "and the template, for one that knows what to do with it",
    );
    assert.equal(record.attributes.userId, 42, "arguments are attributes, named by their hole");
    assert.equal(record.attributes.amountCents, 1999);
  });
});

test("re-rendering the template from its attributes reproduces the body exactly", async () => {
  // This is the check logpress itself makes before it takes the template
  // fast path. Any disagreement and the record is mined like an ordinary
  // line: correct, but the storage win is gone and nothing says so.
  await withCollector(async (client, collector) => {
    client.log.info("set {{a,b}} of {n} at {ratio} on {flag}", { n: 3, ratio: 0.25, flag: true });
    client.log.info("trailing brace {n}}", { n: 1 });
    client.log.info("unterminated {n", {});
    await client.flush();

    for (const record of collector.logs) {
      const template = record.attributes[ORIGINAL_FORMAT];
      if (template === undefined) continue;
      assert.equal(rerender(template, record.attributes), record.body, `re-rendered ${template}`);
    }
    assert.equal(collector.logs[0].body, "set {a,b} of 3 at 0.25 on true");
    assert.equal(collector.logs[1].body, "trailing brace 1}");
    assert.equal(collector.logs[2].attributes[ORIGINAL_FORMAT], undefined, "no holes, no template");
  });
});

test("a template with no placeholders takes its argument object as attributes", async () => {
  await withCollector(async (client, collector) => {
    client.log.info("started", { port: 8080 });
    await client.flush();

    const [record] = collector.logs;
    assert.equal(record.body, "started");
    assert.equal(record.attributes.port, 8080);
    assert.equal(record.attributes[ORIGINAL_FORMAT], undefined, "nothing to template");
  });
});

test("values keep their type across the wire", async () => {
  await withCollector(async (client, collector) => {
    client.log.info("values", {
      int: 42,
      negative: -7,
      double: 1.5,
      bool: false,
      text: "hello",
      big: 9007199254740993n,
      small: 123n,
      nothing: null,
      missing: undefined,
      bytes: new Uint8Array([0xde, 0xad, 0xbe, 0xef]),
      unsafe: 1e21,
      object: { toString: () => "custom" },
    });
    await client.flush();

    const { attributes } = collector.logs[0];
    assert.equal(attributes.int, 42);
    assert.equal(attributes.negative, -7);
    assert.equal(attributes.double, 1.5);
    assert.equal(attributes.bool, false);
    assert.equal(attributes.text, "hello");
    assert.equal(attributes.big, "9007199254740993", "a bigint past 2^53 goes as its decimal text");
    assert.equal(attributes.small, 123, "one inside the safe range goes as an int");
    assert.equal(attributes.nothing, "", "OTLP has no null");
    assert.equal(attributes.missing, "");
    assert.deepEqual([...attributes.bytes], [0xde, 0xad, 0xbe, 0xef], "bytes stay bytes");
    assert.equal(attributes.unsafe, "1e+21", "an integer too large for an int64 goes as text");
    assert.equal(attributes.object, "custom", "String(v), never JSON.stringify");
  });
});

test("an Error anywhere on the record becomes OTel exception attributes", async () => {
  await withCollector(async (client, collector) => {
    const cause = new Error("upstream refused");
    const failure = new TypeError("card declined", { cause });
    client.log.error("charge failed {code} {err}", { code: 402, err: failure });
    await client.flush();

    const { attributes, body } = collector.logs[0];
    assert.match(body, /^charge failed 402 TypeError: card declined/, "and it renders where its hole is");
    assert.equal(attributes["exception.type"], "TypeError");
    assert.equal(attributes["exception.message"], "card declined");
    assert.match(attributes["exception.stacktrace"], /TypeError: card declined/);
    assert.match(attributes["exception.cause"], /upstream refused/);
  });
});

test("a stack trace is not truncated, because OTLP has no reason to", async () => {
  // @logpress/node caps every string at 256 bytes because its wire format
  // does. This one does not: a stack cut to its top two frames is usually
  // the wrong two.
  await withCollector(async (client, collector) => {
    const deep = (n) => (n === 0 ? new Error("bottom") : deep(n - 1));
    client.log.error("failed {err}", { err: deep(30) });
    await client.flush();

    assert.ok(
      collector.logs[0].attributes["exception.stacktrace"].length > 256,
      "the whole stack, not the first 256 bytes",
    );
  });
});

test("child fields ride along as attributes and a per-call one wins", async () => {
  await withCollector(async (client, collector) => {
    const bound = { requestId: "r-1", tenant: "acme" };
    const child = client.log.child(bound);
    bound.requestId = "mutated";

    child.info("handled {path}", { path: "/pay" });
    child.info("handled {path}", { path: "/pay" }, { tenant: "override" });
    client.log.child({ x: 1 }).child({ x: 2 }).info("deepest wins", {});
    await client.flush();

    assert.equal(collector.logs[0].attributes.requestId, "r-1", "bound once, at child() time");
    assert.equal(collector.logs[0].attributes.tenant, "acme");
    assert.equal(collector.logs[1].attributes.tenant, "override");
    assert.equal(collector.logs[2].attributes.x, 2);
    assert.equal(client.stats().childLoggers, 3);
  });
});

test("severity travels as a number and the matching text", async () => {
  await withCollector(async (client, collector) => {
    client.log.trace("t", {});
    client.log.debug("d", {});
    client.log.info("i", {});
    client.log.warn("w", {});
    client.log.error("e", {});
    client.log.fatal("f", {});
    await client.flush();

    assert.deepEqual(
      collector.logs.map((r) => [r.severityNumber, r.severityText]),
      [
        [1, "TRACE"],
        [5, "DEBUG"],
        [9, "INFO"],
        [13, "WARN"],
        [17, "ERROR"],
        [21, "FATAL"],
      ],
    );
  });
});

test("the resource identifies the service, the instance and the distro", async () => {
  await withCollector(
    async (client, collector) => {
      client.log.info("started", {});
      await client.flush();

      const { resource, scope } = collector.logs[0];
      assert.equal(resource["service.name"], "checkout");
      assert.equal(resource["service.instance.id"], "instance-7");
      assert.equal(resource["telemetry.distro.name"], "@logpress/otel");
      assert.equal(resource["deployment.environment.name"], "staging", "and anything else asked for");
      assert.equal(resource["telemetry.sdk.language"], "nodejs", "the stock OTel attributes survive");
      assert.equal(scope.name, "@logpress/otel");
    },
    { instanceId: "instance-7", resourceAttributes: { "deployment.environment.name": "staging" } },
  );
});

test("expect_ records both outcomes, so a violation rate has a denominator", async () => {
  await withCollector(async (client, collector) => {
    client.log.expect_("balance.non_negative", true, { balance: 10 });
    client.log.expect_("balance.non_negative", false, { balance: -3 });
    await client.flush();

    const [held, violated] = collector.logs;

    assert.equal(held.severityNumber, 9, "holding is INFO");
    assert.equal(held.body, "invariant balance.non_negative held");
    assert.equal(held.attributes[ANOMALY_CLASS], "invariant");
    assert.equal(held.attributes[ANOMALY_NAME], "balance.non_negative");
    assert.equal(held.attributes[ANOMALY_HELD], true);
    assert.equal(held.attributes.balance, 10, "the caller's own context comes too");

    assert.equal(violated.severityNumber, 17, "violating is ERROR");
    assert.equal(violated.body, "invariant balance.non_negative violated");
    assert.equal(violated.attributes[ANOMALY_HELD], false);
  });
});

test("checkpoint marks a named point on the path", async () => {
  await withCollector(async (client, collector) => {
    client.log.checkpoint("cart.validated", { items: 3 });
    await client.flush();

    const [record] = collector.logs;
    assert.equal(record.severityNumber, 9);
    assert.equal(record.body, "checkpoint cart.validated");
    assert.equal(record.attributes[ANOMALY_CLASS], "checkpoint");
    assert.equal(record.attributes[ANOMALY_NAME], "cart.validated");
    assert.equal(record.attributes.items, 3);
    assert.equal(record.attributes[ANOMALY_HELD], undefined, "no invariant here");
    assert.equal(record.attributes[ANOMALY_VALUE], undefined);
  });
});

test("baseline carries a typed value, not a number inside a sentence", async () => {
  await withCollector(async (client, collector) => {
    client.log.baseline("cart.items", 7);
    client.log.baseline("checkout.seconds", 1.25);
    await client.flush();

    assert.equal(collector.logs[0].body, "baseline cart.items 7");
    assert.equal(collector.logs[0].attributes[ANOMALY_CLASS], "baseline");
    assert.equal(collector.logs[0].attributes[ANOMALY_VALUE], 7);
    assert.equal(collector.logs[1].attributes[ANOMALY_VALUE], 1.25, "a double stays a double");
    assert.equal(collector.logs[1].body, "baseline checkout.seconds 1.25");
  });
});

test("the reserved keys cannot be overwritten by a caller's attributes", async () => {
  await withCollector(async (client, collector) => {
    client.log.checkpoint("cart.validated", {
      [ANOMALY_CLASS]: "invariant",
      [ANOMALY_NAME]: "something.else",
    });
    await client.flush();

    const { attributes, body } = collector.logs[0];
    assert.equal(attributes[ANOMALY_CLASS], "checkpoint", "the helper owns its class");
    assert.equal(attributes[ANOMALY_NAME], "cart.validated");
    assert.equal(body, "checkpoint cart.validated", "and the body still matches the attributes");
  });
});

test("declared-anomaly records are ordinary OTLP", async () => {
  await withCollector(async (client, collector) => {
    client.log.expect_("balance.non_negative", false);
    client.log.checkpoint("cart.validated");
    client.log.baseline("cart.items", 7);
    await client.flush();

    for (const record of collector.logs) {
      assert.equal(typeof record.body, "string", "a string body, not a structured one");
      assert.ok(record.severityNumber >= 1 && record.severityNumber <= 24);
      for (const [key, value] of Object.entries(record.attributes)) {
        assert.equal(typeof key, "string");
        assert.ok(
          ["string", "number", "boolean"].includes(typeof value),
          `${key} is a scalar attribute any collector accepts`,
        );
      }
    }
  });
});

/**
 * The agent's re-render, in the test's own words: split on the same grammar,
 * substitute the attribute each hole names. Not the package's own
 * renderer: that would only prove it agrees with itself.
 */
function rerender(template, attributes) {
  let out = "";
  let i = 0;
  while (i < template.length) {
    if (template[i] === "{" && template[i + 1] === "{") {
      out += "{";
      i += 2;
    } else if (template[i] === "}" && template[i + 1] === "}") {
      out += "}";
      i += 2;
    } else if (template[i] === "{") {
      const close = template.indexOf("}", i + 1);
      if (close < 0) {
        out += template.slice(i);
        break;
      }
      const value = attributes[template.slice(i + 1, close)];
      out += value instanceof Uint8Array ? Buffer.from(value).toString("hex") : String(value);
      i = close + 1;
    } else {
      out += template[i];
      i++;
    }
  }
  return out;
}
