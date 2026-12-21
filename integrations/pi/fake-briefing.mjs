#!/usr/bin/env node
// Stand-in for the `briefing` CLI in smoke-test.mjs. `present`/`demo` create `fixture-id`,
// taking BRIEFING_TEST_CREATE_MS to do it (as starting the hub can). BRIEFING_TEST_STATUS picks
// what `await` returns: completed (default), cancelled, pending, failed, expired, or wait (block until
// `cancel` succeeds or a signal stops the wait). BRIEFING_TEST_CANCEL overrides the cancel reply.
import { appendFileSync, readFileSync } from "node:fs";
import { join } from "node:path";

const [command, id] = process.argv.slice(2);
const cancelled = () => join(process.env.BRIEFING_TEST_DIR, "cancelled");
const url = "http://fixture.invalid/briefing/fixture-id";

if (command === "schema") {
  console.log(JSON.stringify({ type: "object", properties: {}, additionalProperties: false }));
} else if (command === "guidance") {
  console.log(JSON.stringify(["Fixture briefing guidance"]));
} else if (command === "present" || command === "demo") {
  // Record the session tag the extension passed, for the smoke test to check.
  appendFileSync(join(process.env.BRIEFING_TEST_DIR, "sessions"), `${process.env.BRIEFING_HARNESS} ${process.env.BRIEFING_SESSION}\n`);
  process.stdin.resume();
  process.stdin.on("data", () => {});
  process.stdin.on("end", () =>
    setTimeout(() => {
      console.log(JSON.stringify({ briefingId: "fixture-id", status: "active", url }));
      process.exit(0);
    }, Number(process.env.BRIEFING_TEST_CREATE_MS || 0)),
  );
} else if (command === "cancel") {
  appendFileSync(join(process.env.BRIEFING_TEST_DIR, "attempts"), `${id}\n`);
  const reply = process.env.BRIEFING_TEST_CANCEL;
  if (reply === "failed") {
    console.error("fixture hub unreachable");
    process.exitCode = 1;
  } else if (reply === "malformed") {
    console.log(JSON.stringify({ briefingId: id, cancelled: "true" }));
  } else {
    const accepted = reply !== "false";
    if (accepted) appendFileSync(cancelled(), `${id}\n`);
    console.log(JSON.stringify({ briefingId: id, cancelled: accepted }));
  }
} else if (command === "await") {
  const status = process.env.BRIEFING_TEST_STATUS || "completed";
  if (status === "expired") {
    console.error(`error: briefing ${id} not found (it may have expired)`);
    process.exit(1);
  }
  const finish = (status) => {
    const feedback = status === "pending" ? undefined : { questions: [], annotations: [], notes: [] };
    console.log(JSON.stringify({ briefingId: id, status, feedback }));
    process.exit(0);
  };
  const isCancelled = () => {
    try {
      return readFileSync(cancelled(), "utf8").split("\n").includes(id);
    } catch {
      return false;
    }
  };
  // Handlers first: the test acts as soon as it sees the ready event.
  for (const signal of ["SIGINT", "SIGHUP"]) process.on(signal, () => process.exit(130));
  console.error(JSON.stringify({ event: "ready", briefingId: id, url }));
  if (status === "wait") {
    setInterval(() => isCancelled() && finish("cancelled"), 20);
  } else if (status === "failed") {
    console.error("fixture failure");
    process.exit(1);
  } else {
    finish(status);
  }
}
