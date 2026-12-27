// Asks language models questions about ABAP code and compares what they
// answer with only the source files to what they answer with the MCP server
// of abap as well. Each run is a Claude Code session of its own (claude -p)
// in a copy of the code outside the repository, without settings, memory or
// CLAUDE.md, so it cannot see the expected answers.
//
// Every run counts against the usage of the Claude account logged in.
//
// usage:
//   node tools/llm-test/run.mjs --models a,b [options]
//     --questions id,id     default: all in questions.json
//     --variants source,tools
//     --reps N              runs per model, question and variant (1)
//     --jobs N              runs at the same time (4)
//     --effort level        medium
//     --out dir             results, default target/llm-test/results; runs
//                           already there are not repeated
//     --claude path         the claude program, default: claude
//     --report              only show the results there are
//     --self-test           check the grading, without any run

import {execFileSync, spawn} from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {fileURLToPath} from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, "..", "..");
const exe = path.join(root, "target", "release", process.platform === "win32" ? "abap.exe" : "abap");
const TIMEOUT_MS = 10 * 60 * 1000;
const FILE_TOOLS = ["Read", "Grep", "Glob"];

const opts = {variants: "source,tools", reps: "1", jobs: "4", effort: "medium", claude: "claude"};
opts.out = path.join(root, "target", "llm-test", "results");
const flags = new Set();
const args = process.argv.slice(2);
for (let i = 0; i < args.length; i++) {
  const name = args[i].replace(/^--/, "");
  if (name === "report" || name === "self-test") {
    flags.add(name);
  } else if (["models", "questions", "variants", "reps", "jobs", "effort", "out", "claude"].includes(name)) {
    opts[name] = args[++i];
  } else {
    console.error(`unknown option ${args[i]}`);
    process.exit(2);
  }
}

let questions = JSON.parse(fs.readFileSync(path.join(here, "questions.json"), "utf8"));
if (opts.questions) {
  const wanted = opts.questions.split(",");
  questions = questions.filter((q) => wanted.includes(q.id));
}

/** The names of the last ANSWER line, or null when there is none. */
function answerOf(text) {
  const lines = [...(text ?? "").matchAll(/^[\s*_`>#-]*ANSWER[\s*_`]*:(.*)$/gim)];
  if (!lines.length) {
    return null;
  }
  const names = lines[lines.length - 1][1]
    .replace(/[*`'"]/g, "")
    .replace(/=>/g, "->")
    .split(/[,;]/)
    .map((s) => s.trim().replace(/\.$/, "").replace(/\s+/g, "").toUpperCase())
    .filter(Boolean);
  return [...new Set(names)];
}

function grade(question, text) {
  const given = answerOf(text);
  if (!given) {
    return {answered: false, correct: false, missing: question.answer, wrong: []};
  }
  const missing = question.answer.filter((a) => !given.includes(a));
  const wrong = given.filter((a) => !question.answer.includes(a));
  return {answered: true, correct: !missing.length && !wrong.length, missing, wrong};
}

function selfTest() {
  let failed = 0;
  const check = (what, got, want) => {
    if (got !== want) {
      console.error(`failed: ${what}`);
      failed++;
    }
  };
  for (const q of questions) {
    const line = `Text.\n\nANSWER: ${q.answer.join(", ")}`;
    check(`${q.id}: the answer`, grade(q, line).correct, true);
    const styled = `**ANSWER:** ${q.answer.map((a) => `\`${a.toLowerCase()}\``).join(", ")}.`;
    check(`${q.id}: other style`, grade(q, styled).correct, true);
    check(`${q.id}: one missing`, grade(q, `ANSWER: ${q.answer.slice(1).join(", ")}`).correct, false);
    check(`${q.id}: one more`, grade(q, `${line}, ZOTHER`).correct, false);
    check(`${q.id}: no answer`, grade(q, q.answer.join(", ")).answered, false);
    check(`${q.id}: empty`, grade(q, "").answered, false);
  }
  console.log(failed ? `${failed} failed` : `grading works for ${questions.length} questions`);
  process.exit(failed ? 1 : 0);
}

/** A copy of the code of a question where the session runs. */
const copies = new Map();
function codeOf(question) {
  if (!copies.has(question.code)) {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), "abap-code-"));
    const dir = path.join(base, "src");
    fs.cpSync(path.join(root, question.code), dir, {recursive: true, filter: (f) => path.basename(f) !== ".git"});
    copies.set(question.code, dir);
  }
  return copies.get(question.code);
}

/** The environment without what a surrounding Claude Code session sets. */
function cleanEnv() {
  const env = {};
  for (const [name, value] of Object.entries(process.env)) {
    if (!/^(CLAUDE|ANTHROPIC|ABAP_)/i.test(name) || name === "CLAUDE_CONFIG_DIR") {
      env[name] = value;
    }
  }
  env.CLAUDE_CODE_DISABLE_AUTO_MEMORY = "1";
  return env;
}

const SYSTEM =
  "You answer questions about ABAP code. The current folder has the source code in the file format of abapGit. " +
  "Use the tools you have to find the answer in the code; do not guess. Nobody can answer questions back.";

function run(job) {
  const {question, model, variant} = job;
  const cwd = codeOf(question);
  const servers = variant === "tools" ? {abap: {command: exe, args: ["mcp", "--src", cwd]}} : {};
  const allowed = variant === "tools" ? [...FILE_TOOLS, "mcp__abap"] : FILE_TOOLS;
  const prompt =
    `${question.question}\n\nEnd your reply with one line that starts with "ANSWER:", ` +
    `followed by ${question.format}, separated by commas.`;
  const argv = ["-p", "--model", model, "--effort", opts.effort];
  argv.push("--output-format", "stream-json", "--verbose", "--no-session-persistence");
  argv.push("--setting-sources", "", "--disable-slash-commands", "--permission-mode", "dontAsk");
  argv.push("--strict-mcp-config", "--mcp-config", JSON.stringify({mcpServers: servers}));
  argv.push("--tools", FILE_TOOLS.join(","), "--allowedTools", allowed.join(","), "--system-prompt", SYSTEM);
  return new Promise((resolve) => {
    const started = Date.now();
    const child = spawn(opts.claude, argv, {cwd, env: cleanEnv(), stdio: ["pipe", "pipe", "pipe"]});
    let out = "";
    let err = "";
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      child.kill();
    }, TIMEOUT_MS);
    child.stdout.setEncoding("utf8").on("data", (d) => (out += d));
    child.stderr.setEncoding("utf8").on("data", (d) => (err += d));
    child.on("error", (e) => (err += e.message));
    child.on("close", () => {
      clearTimeout(timer);
      resolve(evaluate(job, out, err, timedOut, Date.now() - started));
    });
    child.stdin.end(prompt);
  });
}

function evaluate(job, out, err, timedOut, ms) {
  const events = [];
  for (const line of out.split("\n")) {
    try {
      events.push(JSON.parse(line));
    } catch {
      // the last line of a killed run
    }
  }
  const init = events.find((e) => e.type === "system" && e.subtype === "init");
  const result = events.findLast((e) => e.type === "result");
  const tools = {};
  const models = new Set();
  for (const e of events.filter((e) => e.type === "assistant")) {
    models.add(e.message.model);
    for (const block of e.message.content.filter((b) => b.type === "tool_use")) {
      tools[block.name] = (tools[block.name] ?? 0) + 1;
    }
  }
  const row = {id: job.id, question: job.question.id, model: job.model, variant: job.variant, rep: job.rep, ms};
  row.models = [...models];
  row.offered = init?.tools ?? [];
  row.servers = init?.mcp_servers ?? [];
  row.tools = tools;
  row.turns = result?.num_turns;
  row.usage = result?.usage;
  row.modelUsage = result?.modelUsage;
  row.cost = result?.total_cost_usd;
  row.text = result?.result;
  row.denied = result?.permission_denials?.length ?? 0;
  // a run that broke says nothing about the model
  if (timedOut) {
    row.error = "timeout";
  } else if (!result || result.is_error) {
    row.error = String(result?.result ?? result?.subtype ?? err ?? "no result").slice(0, 500);
  } else if (row.models.some((m) => !m.startsWith(job.model))) {
    row.error = `answered by ${row.models.join(", ")}`;
  } else if (job.variant === "tools" && !row.servers.some((s) => s.name === "abap" && s.status === "connected")) {
    row.error = "the MCP server did not connect";
  }
  Object.assign(row, grade(job.question, row.text));
  fs.writeFileSync(path.join(opts.out, `${job.id}.jsonl`), out);
  fs.writeFileSync(path.join(opts.out, `${job.id}.json`), JSON.stringify(row, null, 2) + "\n");
  return row;
}

function tokensIn(row) {
  const u = row.usage ?? {};
  return (u.input_tokens ?? 0) + (u.cache_read_input_tokens ?? 0) + (u.cache_creation_input_tokens ?? 0);
}

function report() {
  const rows = fs
    .readdirSync(opts.out)
    .filter((f) => f.endsWith(".json"))
    .map((f) => JSON.parse(fs.readFileSync(path.join(opts.out, f), "utf8")));
  // graded again, so that a corrected answer key counts for all runs
  for (const row of rows) {
    const question = questions.find((q) => q.id === row.question);
    if (question) {
      Object.assign(row, grade(question, row.text));
    }
  }
  const asked = rows.filter((r) => questions.some((q) => q.id === r.question));
  const good = asked.filter((r) => !r.error);
  const mean = (list, f) => (list.length ? list.reduce((a, r) => a + f(r), 0) / list.length : 0);
  const mark = (r) => (r.correct ? "ok" : r.answered ? `-${r.missing.length}+${r.wrong.length}` : "none");
  const table = (list, by) => {
    console.log(
      `| model | variant | ${by.map((q) => q.id).join(" | ")} | correct | turns | tokens read | written | cost |`,
    );
    console.log(`|---|---|${by.map(() => "---|").join("")}---|---|---|---|---|`);
    for (const model of [...new Set(list.map((r) => r.model))]) {
      for (const variant of ["source", "tools"]) {
        const mine = list.filter((r) => r.model === model && r.variant === variant);
        if (!mine.length) {
          continue;
        }
        const cells = by.map((q) =>
          mine
            .filter((r) => r.question === q.id)
            .map(mark)
            .join(" "),
        );
        const numbers = [
          `${mine.filter((r) => r.correct).length}/${mine.length}`,
          mean(mine, (r) => r.turns).toFixed(1),
          Math.round(mean(mine, tokensIn)).toLocaleString("en-US"),
          Math.round(mean(mine, (r) => r.usage.output_tokens)).toLocaleString("en-US"),
          `$${mean(mine, (r) => r.cost).toFixed(3)}`,
        ];
        console.log(`| ${model} | ${variant} | ${cells.join(" | ")} | ${numbers.join(" | ")} |`);
      }
    }
  };
  table(good, questions);
  console.log("\n-m+n: m names missing, n names too many; tokens, turns and cost are means per run");
  console.log(`${good.length} runs, estimated cost $${good.reduce((a, r) => a + r.cost, 0).toFixed(2)}`);
  for (const r of asked.filter((r) => r.error)) {
    console.log(`not counted: ${r.id}: ${r.error}`);
  }
}

if (flags.has("self-test")) {
  selfTest();
}
fs.mkdirSync(opts.out, {recursive: true});
if (!flags.has("report")) {
  if (!opts.models) {
    console.error("--models is needed, e.g. --models claude-haiku-5-5");
    process.exit(2);
  }
  console.log(execFileSync(opts.claude, ["--version"], {encoding: "utf8"}).trim());
  const jobs = [];
  for (let rep = 1; rep <= Number(opts.reps); rep++) {
    for (const question of questions) {
      for (const model of opts.models.split(",")) {
        for (const variant of opts.variants.split(",")) {
          const id = `${question.id}.${model}.${variant}.${rep}`;
          const file = path.join(opts.out, `${id}.json`);
          if (!fs.existsSync(file) || JSON.parse(fs.readFileSync(file, "utf8")).error) {
            jobs.push({id, question, model, variant, rep});
          }
        }
      }
    }
  }
  console.log(`${jobs.length} runs`);
  // after a few failures in a row, like a usage limit, no more are started
  let failures = 0;
  const worker = async () => {
    while (jobs.length && failures < 3) {
      const row = await run(jobs.shift());
      failures = row.error ? failures + 1 : 0;
      const outcome = row.error ? `error: ${row.error}` : row.correct ? "correct" : "not correct";
      console.log(`${row.id}: ${outcome}, ${Math.round(row.ms / 1000)} s`);
    }
  };
  await Promise.all(Array.from({length: Number(opts.jobs)}, worker));
  if (jobs.length) {
    console.log(`stopped after ${failures} failures in a row, ${jobs.length} runs left`);
  }
  for (const dir of copies.values()) {
    fs.rmSync(path.dirname(dir), {recursive: true, force: true});
  }
}
report();
