#!/usr/bin/env python3
"""Build the Codex handoff page from plan.json, house-rules.md and stories/*.md.

    python3 docs/codex/build.py                 # check, then write docs/codex/handoff.html
    python3 docs/codex/build.py --out page.html # write elsewhere
    python3 docs/codex/build.py --check         # check only
    python3 docs/codex/build.py --prompt 405    # print one story's full prompt

Standard library only. The page is one self-contained file: no external fonts,
scripts or images, so it can be opened offline, attached or handed to Codex.
"""
import argparse
import html
import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent

STATUS = {
    "ready": "Ready to paste",
    "waiting": "Waiting on gate",
    "pr-open": "PR open",
    "in-review": "In review",
    "merged": "Merged",
    "planned": "Planned",
    "mapped": "Mapped, prompt later",
    "decision": "Needs Chris",
}
WORKING = {"pr-open", "in-review"}


def load():
    plan = json.loads((HERE / "plan.json").read_text(encoding="utf-8"))
    rules = (HERE / "house-rules.md").read_text(encoding="utf-8")
    return plan, rules


def base_of(plan, s):
    return s.get("base") or plan["base"]


def wave_of(plan, n):
    return next(w for w in plan["waves"] if w["n"] == n)


def has_prompt(plan, s):
    return s["owner"] == "codex" and wave_of(plan, s["wave"]).get("prompts") and "prompt" in s


def prompt_for(plan, rules, s):
    body = (HERE / s["prompt"]).read_text(encoding="utf-8").strip()
    base = base_of(plan, s)
    r = (rules.replace("{{BASE}}", base)
              .replace("{{BRANCH}}", s["branch"])
              .replace("{{ISSUE}}", str(s["issue"])))
    if not s.get("closes", True):
        r = r.replace("Start with `Closes #%s`" % s["issue"],
                      "Start with `Refs #%s` (the reviewer decides whether it closes)" % s["issue"])
    head = (f"# RepoSync story #{s['issue']}: {s['title']}\n\n"
            f"Issue: https://github.com/{plan['repo']}/issues/{s['issue']}\n"
            f"Branch: `{s['branch']}`, draft PR into `{base}`.\n\n")
    return head + r.strip() + "\n\n" + body + "\n"


def check(plan):
    errors = []
    ids = [s["id"] for s in plan["stories"]]
    if len(ids) != len(set(ids)):
        errors.append("story ids are not unique")
    lanes = {l["id"] for l in plan["lanes"]}
    waves = {w["n"] for w in plan["waves"]}
    for s in plan["stories"]:
        if s["lane"] not in lanes:
            errors.append(f"{s['id']}: unknown lane {s['lane']}")
        if s["wave"] not in waves:
            errors.append(f"{s['id']}: unknown wave {s['wave']}")
        if s["status"] not in STATUS:
            errors.append(f"{s['id']}: unknown status {s['status']}")
        for a in s.get("after", []):
            if a not in ids:
                errors.append(f"{s['id']}: after unknown story {a}")
        if s["owner"] == "codex" and wave_of(plan, s["wave"]).get("prompts"):
            if not s.get("prompt") or not (HERE / s["prompt"]).is_file():
                errors.append(f"{s['id']}: wave {s['wave']} needs a prompt file")
                continue
            if not re.fullmatch(r"codex/%s-[a-z0-9-]+" % s["issue"], s.get("branch", "")):
                errors.append(f"{s['id']}: branch must be codex/{s['issue']}-<slug>")
            text = (HERE / s["prompt"]).read_text(encoding="utf-8")
            if f"#{s['issue']}" not in text:
                errors.append(f"{s['id']}: prompt does not name #{s['issue']}")
    # One owner per file or folder within a wave (stories on another base share no files).
    for w in plan["waves"]:
        owned = []
        for s in plan["stories"]:
            if s["wave"] == w["n"] and s["owner"] == "codex":
                owned += [(base_of(plan, s) + ":" + p, s["id"]) for p in s.get("owns", [])]
        for i, (p, a) in enumerate(owned):
            for q, b in owned[i + 1:]:
                if a != b and (p == q or p.startswith(q.rstrip("/") + "/") or q.startswith(p.rstrip("/") + "/")):
                    errors.append(f"wave {w['n']}: {p} owned by {a} and {q} by {b}")
    return errors


# ---------------------------------------------------------------- transit map
def transit_map(plan):
    lanes = plan["lanes"]
    waves = sorted(plan["waves"], key=lambda w: w["n"])
    left, colw, top, rowh = 178, 212, 86, 64
    W = left + colw * len(waves) + 16
    H = top + rowh * len(lanes) + 10
    lane_y = {l["id"]: top + i * rowh + rowh / 2 for i, l in enumerate(lanes)}
    color = {l["id"]: l["color"] for l in lanes}
    pos = {}
    for l in lanes:
        for w in waves:
            cell = [s for s in plan["stories"] if s["lane"] == l["id"] and s["wave"] == w["n"]]
            for k, s in enumerate(cell):
                x = left + w["n"] * colw + colw * (k + 1) / (len(cell) + 1)
                pos[s["id"]] = (x, lane_y[l["id"]], k % 2 == 1 and len(cell) > 1)
    out = [f'<svg viewBox="0 0 {W} {H}" role="img" aria-label="Transit map: one line per work lane, '
           f'stations are stories, columns are waves, dashed bars are the gates between waves; the Claude track runs on top.">',
           '<defs><marker id="arr" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto">'
           '<path d="M0 0L8 4L0 8z" fill="currentColor"/></marker></defs>']
    for w in waves:
        x = left + w["n"] * colw
        out.append(f'<rect x="{x + 4}" y="{top - 6}" width="{colw - 8}" height="{rowh * len(lanes) + 4}" rx="10" class="col{" alt" if w["n"] % 2 else ""}"/>')
        out.append(f'<text x="{x + colw / 2}" y="26" class="wh" text-anchor="middle">{html.escape(w["name"])}</text>')
        if w["n"] > 0:
            out.append(f'<line x1="{x}" y1="{top - 30}" x2="{x}" y2="{H - 4}" class="gate g-{w["gate_state"]}"/>')
            out.append(f'<text x="{x}" y="{top - 36}" text-anchor="middle" class="gl">Gate {w["n"]}</text>')
    for l in lanes:
        y = lane_y[l["id"]]
        out.append(f'<text x="14" y="{y + 4}" class="ln" fill="{l["color"]}">{html.escape(l["name"])}</text>')
        out.append(f'<line x1="{left}" y1="{y}" x2="{W - 16}" y2="{y}" stroke="{l["color"]}" class="rail"/>')
        st = sorted((s for s in plan["stories"] if s["lane"] == l["id"]), key=lambda s: pos[s["id"]][0])
        for a, b in zip(st, st[1:]):
            dashed = " dash" if b["status"] in ("mapped", "decision") else ""
            out.append(f'<line x1="{pos[a["id"]][0]}" y1="{y}" x2="{pos[b["id"]][0]}" y2="{y}" stroke="{l["color"]}" class="track{dashed}"/>')
    for s in plan["stories"]:
        for a in s.get("after", []):
            (x1, y1, _), (x2, y2, _) = pos[a], pos[s["id"]]
            if y1 == y2:
                continue
            mx = (x1 + x2) / 2
            out.append(f'<path d="M{x1:.0f} {y1:.0f} C{mx:.0f} {y1:.0f} {mx:.0f} {y2:.0f} {x2 - 12:.0f} {y2:.0f}" class="dep" marker-end="url(#arr)"/>')
    for s in plan["stories"]:
        x, y, up = pos[s["id"]]
        c = color[s["lane"]]
        label = f"#{s['issue']}" if s.get("issue") else ("Decision" if s["status"] == "decision" else "Claude")
        tip = html.escape(f"{label} {s['title']} ({STATUS[s['status']]})")
        out.append(f'<g class="st"><title>{tip}</title>')
        if s["status"] == "decision":
            out.append(f'<path d="M{x} {y - 10}L{x + 10} {y}L{x} {y + 10}L{x - 10} {y}z" class="node dash" stroke="{c}"/>')
        elif s["status"] == "merged":
            out.append(f'<circle cx="{x}" cy="{y}" r="9" fill="{c}" stroke="{c}" stroke-width="3"/>')
        elif s["status"] in WORKING or s["owner"] == "claude":
            out.append(f'<circle cx="{x}" cy="{y}" r="9" fill="{c}" stroke="{c}" stroke-width="3"/>'
                       f'<circle cx="{x}" cy="{y}" r="3.5" class="hole"/>')
        else:
            dash = " dash" if s["status"] == "mapped" else ""
            out.append(f'<circle cx="{x}" cy="{y}" r="9" class="node{dash}" stroke="{c}"/>')
        ty1, ty2 = (y - 28, y - 15) if up else (y + 25, y + 38)
        out.append(f'<text x="{x}" y="{ty1}" text-anchor="middle" class="sn">{html.escape(label)}</text>')
        out.append(f'<text x="{x}" y="{ty2}" text-anchor="middle" class="ss">{html.escape(s["short"])}</text></g>')
    out.append("</svg>")
    return "\n".join(out)


# ---------------------------------------------------------------- page
def badge(status):
    return f'<span class="b s-{status}">{STATUS[status]}</span>'


def card(plan, rules, s, lanes):
    lane = lanes[s["lane"]]
    issue = s.get("issue")
    kind = "pull" if s.get("kind") == "pr" else "issues"
    link = (f'<a href="https://github.com/{plan["repo"]}/{kind}/{issue}">#{issue}</a>' if issue else "")
    who = {"codex": "Codex", "claude": "Claude", "decision": "Decision"}[s["owner"]]
    parts = [f'<article class="card" id="s-{html.escape(s["id"])}" style="--lane:{lane["color"]}">',
             f'<div class="meta"><span class="who w-{s["owner"]}">{who}</span>{badge(s["status"])}'
             f'<span class="lane">{html.escape(lane["name"])}</span></div>',
             f'<h3>{link + " " if link else ""}{html.escape(s["title"])}</h3>']
    if s.get("branch"):
        parts.append(f'<p class="br"><code>{html.escape(s["branch"])}</code></p>')
    if s.get("base") and s["base"] != plan["base"]:
        parts.append(f'<p class="base">Base: <code>{html.escape(s["base"])}</code></p>')
    if s.get("note"):
        parts.append(f'<p class="note">{html.escape(s["note"])}</p>')
    if s.get("owns"):
        parts.append('<p class="owns"><span>Owns</span> ' + " ".join(
            f"<code>{html.escape(p)}</code>" for p in s["owns"]) + "</p>")
    if s.get("after"):
        names = ", ".join(next((f"#{o['issue']}" if o.get("issue") else o["short"]) for o in plan["stories"] if o["id"] == a) for a in s["after"])
        parts.append(f'<p class="after">After {html.escape(names)}</p>')
    if has_prompt(plan, s):
        text = prompt_for(plan, rules, s)
        words = len(text.split())
        parts.append(f'<div class="act"><button type="button" class="copy" data-id="{html.escape(s["id"])}" data-label="Copy prompt">Copy prompt</button>'
                     f'<span class="wc">{words:,} words, house rules included</span></div>'
                     f'<details><summary>Show the full prompt</summary><pre>{html.escape(text)}</pre></details>')
    elif s["owner"] == "codex" and s["status"] == "mapped":
        parts.append('<p class="later">Prompt written once the earlier waves land, so it matches what merged.</p>')
    parts.append("</article>")
    return "\n".join(parts)


def gate_checks(plan, w):
    """Shell commands that show whether wave w's gate has cleared."""
    repo = plan["repo"]
    lines = [f"R={repo}"]
    prev = [s for s in plan["stories"] if s["wave"] == w["n"] - 1 and s["owner"] == "codex" and s.get("branch")]
    if prev:
        lines.append("# every story of the previous wave merged (expect: true on each line)")
        lines.append("for b in " + " ".join(s["branch"] for s in prev) + "; do")
        lines.append("  printf '%s ' \"$b\"; gh api \"repos/$R/pulls?head=${R%%/*}:$b&state=closed\" --jq 'map(select(.merged_at)) | length > 0'")
        lines.append("done")
    for n in w.get("prs", []):
        lines.append(f"gh api repos/$R/pulls/{n} --jq .merged   # expect: true (PR #{n})")
    lines.append("# and Chris has said this wave may start")
    return "\n".join(lines)


def wave_runner(plan, rules, w):
    ss = [s for s in plan["stories"] if s["wave"] == w["n"] and has_prompt(plan, s)]
    head = ((HERE / "wave-runner.md").read_text(encoding="utf-8")
            .replace("{{WAVE}}", str(w["n"])).replace("{{COUNT}}", str(len(ss)))
            .replace("{{GATE_CHECKS}}", gate_checks(plan, w)))
    order = "\n".join(f"{i + 1}. #{s['issue']} {s['title']} (base `{base_of(plan, s)}`, branch `{s['branch']}`)" for i, s in enumerate(ss))
    body = ("\n\n" + "=" * 72 + "\n\n").join(prompt_for(plan, rules, s) for s in ss)
    return head.strip() + "\n\nOrder:\n\n" + order + "\n\n" + "=" * 72 + "\n\n" + body


def copy_btn(key, label, note=""):
    n = f'<span class="wc">{html.escape(note)}</span>' if note else ""
    return f'<div class="act"><button type="button" class="copy" data-id="{html.escape(key)}" data-label="{html.escape(label)}">{html.escape(label)}</button>{n}</div>'


def page(plan, rules):
    lanes = {l["id"]: l for l in plan["lanes"]}
    codex = [s for s in plan["stories"] if s["owner"] == "codex"]
    written = [s for s in codex if has_prompt(plan, s)]
    waves = sorted(plan["waves"], key=lambda w: w["n"])
    prompts = {s["id"]: prompt_for(plan, rules, s) for s in written}
    for w in waves:
        if any(s["wave"] == w["n"] for s in written):
            prompts[f"wave-{w['n']}"] = wave_runner(plan, rules, w)
    prompts["rules"] = rules.strip() + "\n"
    data = json.dumps(prompts, ensure_ascii=False).replace("</", "<\\/")
    guarded = [s for s in written if base_of(plan, s) == plan["base"]]
    figures = [
        (len(written), "Codex prompts written, house rules included"),
        (len([w for w in waves if any(s["wave"] == w["n"] for s in written)]), "gated waves to paste"),
        (len(guarded), "stories that add regression guards"),
        (len([s for s in plan["stories"] if s["owner"] == "claude" and s["status"] != "merged"]), "items left on Claude's track"),
    ]
    waves_html = []
    for w in waves:
        ss = [s for s in plan["stories"] if s["wave"] == w["n"]]
        state = {"open": "Open", "waiting": "Waiting", "decision": "Needs Chris"}[w["gate_state"]]
        n_codex = len([s for s in ss if s["owner"] == "codex"])
        n_written = len([s for s in ss if has_prompt(plan, s)])
        extra = ""
        if n_written:
            extra = (f'<details class="gc"><summary>Check this gate from a terminal</summary><pre>{html.escape(gate_checks(plan, w))}</pre></details>'
                     + copy_btn(f"wave-{w['n']}", f"Copy whole wave {w['n']} for one Codex task",
                                f"{n_written} stories in order, with the gate check and a final report table"))
        waves_html.append(
            f'<section class="band wave" id="wave-{w["n"]}"><div class="wrap">'
            f'<div class="wh2"><h2>{html.escape(w["name"])}</h2><p class="cnt">{n_codex} Codex, '
            f'{len(ss) - n_codex} Claude or decision</p></div>'
            f'<div class="gatebox g-{w["gate_state"]}"><p><b>{"Gate " + str(w["n"]) if w["n"] else "Status"}: {state}.</b> {html.escape(w["gate"])}</p>{extra}</div>'
            f'<div class="grid">' + "\n".join(card(plan, rules, s, lanes) for s in ss) + "</div></div></section>")
    defaults = "".join(f"<li>{html.escape(d)}</li>" for d in plan["defaults"])
    excluded = "".join(f"<tr><td>{html.escape(a)}</td><td>{html.escape(b)}</td></tr>" for a, b in plan["excluded"])
    nav = ('<a href="#start">Start here</a><a href="#map">Map</a>'
           + "".join(f'<a href="#wave-{w["n"]}">{html.escape(w["name"])}</a>' for w in waves)
           + '<a href="#guards">Regression guards</a><a href="#review">Review and merge</a><a href="#defaults">Defaults</a>')
    first_wait = next((w for w in waves if w["n"] > 0 and w["gate_state"] != "open"), None)
    gate_line = (f'Next gate: {html.escape(first_wait["name"])}. {html.escape(first_wait["gate"])}'
                 if first_wait else "Every written wave is open.")
    headline = f"{len(written)} Codex prompts to finish the Reliability epic, in {figures[1][0]} gated waves"
    legend = "".join(f'<span><i style="background:{l["color"]}"></i>{html.escape(l["name"])}</span>' for l in plan["lanes"])
    guard_rows = "".join(
        f'<tr><td>#{s["issue"]}</td><td><code>docs/reliability/regression-guards/{s["issue"]}.json</code></td><td>{html.escape(s["title"])}</td><td>{html.escape(next(w["name"] for w in waves if w["n"] == s["wave"]))}</td></tr>'
        for s in guarded)
    return TEMPLATE.format(
        title=html.escape(plan["title"]), headline=html.escape(headline), goal=html.escape(plan["goal"]),
        updated=html.escape(plan["updated"]), base=html.escape(plan["base"]), gate_line=gate_line, nav=nav,
        figures="".join(f'<div><b>{n}</b><span>{html.escape(t)}</span></div>' for n, t in figures),
        map=transit_map(plan), legend=legend, waves="\n".join(waves_html), defaults=defaults,
        excluded=excluded, data=data, guard_rows=guard_rows, repo=html.escape(plan["repo"]),
        rules_btn=copy_btn("rules", "Copy the house rules", "with {{BASE}}, {{BRANCH}} and {{ISSUE}} left as placeholders"),
        rules_html=html.escape(rules.strip()))


TEMPLATE = """<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title>
<meta name="claude:search" content="A self-contained playbook for handing the rest of the RepoSync Reliability epic to Codex running GPT-6.3 Astra: setup steps, house rules, copy-paste prompts per story and per wave with gate checks, a transit-map diagram of lanes by wave with Claude's track, the regression-guard catalog, and the review and merge protocol. Also called a Codex handoff page or prompt board.">
<style>
/* VOICE work: an operating manual shown to a colleague and pasted from
   IDEA a metro map with a timetable under it: lanes are lines, stories are stations, gates are platform barriers
   PICTURE the transit map itself, full width, lanes by wave with gates and Claude's track on top
   COLOUR ice ground, deep ink, hot pink for Claude's track and the one action; each lane its own line colour
   TYPE system UI faces only (the file must work offline): a rounded grotesk stack for headings, system sans for text
   LAYOUT title and four figures, start-here steps, the map, one band per wave of story cards, guards, review; phone stacks to one column */
:root{{color-scheme:light dark;--bg:light-dark(#dff1f7,#06222e);--panel:light-dark(#ffffff,#0b3040);--ink:light-dark(#06222e,#e4f3f8);--mute:light-dark(#3d5a66,#9fbfcb);--line:light-dark(#b9d9e4,#1d4a5c);--pink:#e0165f;--alt:light-dark(#d2eaf2,#082937);
--head:"Avenir Next","Segoe UI Variable Display","Segoe UI",ui-rounded,system-ui,sans-serif;--body:system-ui,-apple-system,"Segoe UI",Roboto,"Helvetica Neue",Arial,sans-serif;--mono:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace}}
*{{box-sizing:border-box;min-width:0}}
html{{scroll-padding-top:64px}}
body{{margin:0;background:var(--bg);color:var(--ink);font:16px/1.55 var(--body);overflow-x:clip}}
h1,h2,h3{{font-family:var(--head);font-weight:700;letter-spacing:-.015em;line-height:1.1;margin:0}}
h1{{font-size:clamp(30px,4.2vw,46px);text-wrap:balance;max-width:22ch}}
h2{{font-size:28px}}
h3{{font-size:19px;margin:6px 0 4px}}
a{{color:inherit;text-decoration-color:var(--pink);text-underline-offset:3px}}
code{{font:13px/1.4 var(--mono);overflow-wrap:anywhere}}
.band{{padding:clamp(24px,3.5vw,48px) max(5vw,16px)}}
.wrap{{max-width:1240px;margin:0 auto}}
.top .wrap{{display:grid;grid-template-columns:minmax(0,1.3fr) minmax(0,1fr);gap:32px;align-items:end}}
.lede{{color:var(--mute);max-width:66ch;margin:14px 0 0}}
.gl1{{margin:10px 0 0;font-weight:600}}
.figs{{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:2px;background:var(--line);border:2px solid var(--line);border-radius:12px;overflow:hidden}}
.figs div{{background:var(--panel);padding:14px 16px}}
.figs b{{display:block;font:700 40px/1 var(--head)}}
.figs span{{color:var(--mute);font-size:14px}}
.start{{background:var(--ink);color:var(--bg)}}
.start .cols>div{{background:color-mix(in srgb,var(--bg) 7%,transparent);border:1px solid color-mix(in srgb,var(--bg) 22%,transparent);border-radius:14px;padding:18px 20px}}
.start h2{{margin-bottom:10px}}.start li{{margin-bottom:10px}}.start code{{background:color-mix(in srgb,var(--bg) 14%,transparent);padding:1px 5px;border-radius:5px}}
.start .warn{{border-left:5px solid var(--pink);padding:8px 12px;background:color-mix(in srgb,var(--pink) 16%,transparent);border-radius:0 8px 8px 0}}
.start details pre{{background:color-mix(in srgb,var(--bg) 10%,transparent);color:var(--bg)}}
.scrollx{{overflow-x:auto;background:var(--panel);border-radius:14px;border:1px solid var(--line)}}
.scrollx svg{{display:block;min-width:980px;width:100%;height:auto;color:var(--ink)}}
svg text{{font-family:var(--body);fill:var(--ink)}}
.wh{{font:700 15px var(--head)}}
.gl{{font-size:12px;fill:var(--mute)}}
.ln{{font:600 13px var(--body)}}
.sn{{font:700 13px var(--head);paint-order:stroke;stroke:var(--panel);stroke-width:4px}}
.ss{{font-size:11.5px;fill:var(--mute);paint-order:stroke;stroke:var(--panel);stroke-width:4px}}
.col{{fill:transparent}}.col.alt{{fill:var(--alt)}}
.rail{{stroke-width:2;opacity:.22}}
.track{{stroke-width:7;stroke-linecap:round}}
.dash{{stroke-dasharray:5 5}}
.node{{fill:var(--panel);stroke-width:4}}
.hole{{fill:var(--panel)}}
.gate{{stroke:var(--ink);stroke-width:2;stroke-dasharray:3 5;opacity:.55}}
.gate.g-decision{{stroke:var(--pink);opacity:.9}}
.dep{{fill:none;stroke:var(--ink);stroke-width:1.4;stroke-dasharray:4 4;opacity:.55}}
figure{{margin:0}}
figcaption{{color:var(--mute);font-size:14px;margin-top:10px;display:flex;flex-wrap:wrap;gap:6px 16px}}
figcaption i{{display:inline-block;width:18px;height:6px;border-radius:3px;margin-right:6px;vertical-align:middle}}
nav.scroll{{display:flex;gap:8px;overflow-x:auto;padding:10px max(5vw,16px);background:var(--ink);position:sticky;top:0;z-index:2;border-top:1px solid color-mix(in srgb,var(--bg) 20%,transparent)}}
nav.scroll a{{flex:none;color:var(--bg);text-decoration:none;padding:6px 12px;border-radius:99px;border:1px solid color-mix(in srgb,var(--bg) 35%,transparent);font-size:14px}}
nav.scroll a:hover,nav.scroll a:focus-visible{{background:var(--pink);border-color:var(--pink);color:#fff}}
.wave:nth-of-type(even){{background:var(--alt)}}
.wh2{{display:flex;flex-wrap:wrap;align-items:baseline;gap:4px 16px}}
.cnt{{margin:0;color:var(--mute)}}
.gatebox{{margin:12px 0 18px;padding:10px 14px;border-left:5px solid var(--ink);background:var(--panel);border-radius:0 10px 10px 0;max-width:90ch}}
.gatebox p{{margin:0}}
.gatebox.g-waiting{{border-color:#d97706}}.gatebox.g-decision{{border-color:var(--pink)}}.gatebox.g-open{{border-color:#0e9384}}
.grid{{display:grid;grid-template-columns:repeat(auto-fill,minmax(min(100%,360px),1fr));gap:14px;align-items:start}}
.card{{background:var(--panel);border:1px solid var(--line);border-top:6px solid var(--lane);border-radius:12px;padding:14px 16px}}
.meta{{display:flex;flex-wrap:wrap;gap:6px;align-items:center;font-size:13px}}
.who,.b{{padding:2px 9px;border-radius:99px;font-weight:600}}
.w-codex{{background:var(--ink);color:var(--bg)}}.w-claude{{background:var(--pink);color:#fff}}.w-decision{{border:1.5px dashed var(--pink)}}
.b{{border:1.5px solid var(--line)}}
.s-waiting{{border-color:#d97706}}.s-ready{{background:#0e7c70;border-color:#0e7c70;color:#fff}}.s-pr-open,.s-in-review{{background:#1f6fd1;border-color:#1f6fd1;color:#fff}}.s-merged{{background:var(--ink);color:var(--bg);border-color:var(--ink)}}.s-decision{{border-color:var(--pink);border-style:dashed}}.s-mapped{{border-style:dashed}}
.lane{{color:var(--mute)}}
.br,.note,.owns,.after,.later,.base{{margin:6px 0;font-size:14px}}
.note,.later,.after{{color:var(--mute)}}
.base{{font-weight:600;color:#8b5e34}}
.owns span{{font-weight:600;margin-right:4px}}
.owns code{{background:var(--alt);padding:1px 5px;border-radius:5px;margin:0 2px 2px 0;display:inline-block}}
.act{{display:flex;flex-wrap:wrap;align-items:center;gap:10px;margin-top:10px}}
.copy{{min-height:44px;padding:0 18px;font:600 15px var(--body);border:0;border-radius:10px;background:var(--pink);color:#fff;cursor:pointer}}
.copy:hover{{filter:brightness(1.08)}}.copy:focus-visible,summary:focus-visible{{outline:3px solid var(--ink);outline-offset:2px}}
.start .copy:focus-visible,.start summary:focus-visible{{outline-color:var(--bg)}}
.copy.done{{background:#0e7c70}}
.wc{{color:var(--mute);font-size:13px}}.start .wc{{color:inherit;opacity:.8}}
details{{margin-top:8px}}summary{{cursor:pointer;font-size:14px;padding:6px 0}}
pre{{overflow-x:auto;white-space:pre-wrap;font:12.5px/1.5 var(--mono);background:var(--alt);padding:12px;border-radius:8px;max-height:520px;overflow-y:auto}}
.cols{{display:grid;grid-template-columns:minmax(0,1fr) minmax(0,1fr);gap:28px}}
.cols li{{margin-bottom:8px}}
table{{border-collapse:collapse;width:100%;font-size:15px}}
td,th{{border-top:1px solid var(--line);padding:8px 6px;vertical-align:top;text-align:left}}td:first-child{{font-weight:600;white-space:nowrap}}
.foot{{color:var(--mute);font-size:14px}}
@media(max-width:860px){{.top .wrap,.cols{{grid-template-columns:minmax(0,1fr)}}}}
@media(max-width:600px){{td:first-child{{white-space:normal}}.figs b{{font-size:32px}}}}
@media print{{nav.scroll,.copy{{display:none}}details{{display:block}}details>*{{display:block}}}}
</style></head><body>
<header class="band top"><div class="wrap">
<div><h1>{headline}</h1>
<p class="lede">{goal}</p>
<p class="gl1">{gate_line}</p></div>
<div class="figs">{figures}</div>
</div></header>
<nav class="scroll" aria-label="Sections">{nav}</nav>
<section class="band start" id="start"><div class="wrap cols">
<div><h2>Start here: Chris hands a wave to Codex</h2><ol>
<li><b>Open Codex on <code>{repo}</code></b> (the Codex app, the web, or the CLI 0.177.1 or later). Give it a sandbox with network for crates, npm and apt, and the <code>gh</code> CLI signed in, so it can open draft PRs.</li>
<li><b>Choose GPT-6.3 Astra.</b> In the app or web, pick it in the model picker. In the CLI, type <code>/model</code> and choose <code>gpt-6.3-astra</code>. Use high reasoning. For the long stories (#405, #412, #418, #429) turn on persistent mode with the &infin; button next to the reasoning slider. It runs longer and uses many more tokens, so leave it off for the small ones.</li>
<li><b>Check the gate.</b> Each wave below has a "Check this gate" block. Start a wave only when every line says <code>true</code> and you have said it may start.</li>
<li><b>Paste.</b> Best: one Codex task per story card ("Copy prompt"), all stories of the wave in parallel. They own different files, so they do not collide. If you would rather run one long task, use "Copy whole wave", which makes Codex do the stories one after another, with one branch and one draft PR each.</li>
<li><b>Tell Claude</b> in the RepoSync project when the draft PRs are open. Claude reviews each one where it is, fixes gaps in one push per PR, and merges after green checks and an independent review. Codex never merges.</li>
<li><b>Confirm the next wave</b> once a wave has merged. Claude updates this page's badges and gates.</li></ol>
<p class="warn">OpenAI says GPT-6.3 Astra is "occasionally more likely to proceed despite warnings or exceed the scope of a user's instructions." So every prompt opens with hard scope and stop rules. A draft PR that stops early and says why counts as a good result.</p></div>
<div><h2>What every prompt makes Codex do</h2><ul>
<li>Work on exactly one story on <code>codex/&lt;issue&gt;-&lt;slug&gt;</code> and open a draft PR into the story's base, which is <code>{base}</code> except for the legacy hotfix. Never touch <code>main</code>, never merge, never tag or release, and never change workflows or a live server.</li>
<li>Edit only the files the story owns. A one-line call-site change in another story's file is allowed only where the story says so, and the PR must name it.</li>
<li>Run the whole gate: <code>cargo fmt</code>, <code>clippy -D warnings</code>, the debug and release builds, <code>cargo test --workspace</code>, the CI Python checks, the regression-guard checks, and the web UI typecheck, lint, tests and build. Put a <b>Local test receipt</b> in the PR with the full SHA and every command. If a check cannot run, say so instead of claiming it passed.</li>
<li>Test with real <code>svn</code>, <code>svnserve</code> and Git. No <code>#[ignore]</code>, no weakened tests, no sleeps used for timing. Use only Git 2.39 features.</li>
<li>Add <code>docs/reliability/regression-guards/&lt;issue&gt;.json</code> naming the tests that prove the fix, and say which of them failed before the change.</li>
<li>Prefer <code>kv_state</code> over a schema migration. If a migration is truly needed, number it above everything merged.</li>
<li>Keep the two wordings in <code>textCatalogue.ts</code> and the docs in step, and list "Found, not fixed" instead of fixing extra things.</li></ul>
{rules_btn}
<details><summary>Read the full house rules</summary><pre>{rules_html}</pre></details></div>
</div></section>
<section class="band" id="map" aria-label="Transit map"><div class="wrap"><figure>
<div class="scrollx">{map}</div>
<figcaption><span>Columns are waves. A dashed bar is the gate that must clear first. Filled stations are Claude's or already running, hollow ones are Codex prompts, and dashed ones wait on a decision. Thin dashed arrows are dependencies across lanes.</span>{legend}</figcaption>
</figure></div></section>
{waves}
<section class="band" id="guards"><div class="wrap cols">
<div><h2>Regression guards: how fixes stay fixed</h2>
<p>Each story adds one file to <code>docs/reliability/regression-guards/</code>, named after its issue, with the tests that prove it. <code>python3 scripts/regression_guards.py --check</code> fails if a listed test is deleted or renamed without updating its file, loses its <code>#[test]</code> attribute, or is marked <code>#[ignore]</code>. <code>cargo test --workspace</code> runs those tests in CI on every push. The last story (#429) adds the full test of the Dec 13 incident, guards for the stories merged before wave 1, and <code>--run</code>, which runs the whole guard set by itself.</p>
<p>Keeping one file per issue means stories in the same wave never edit the same catalog file. Adding the <code>--check</code> step to the CI workflow is Claude's job, done together with the CI decision, because Codex never edits workflows.</p>
<pre>python3 scripts/regression_guards.py --self-test
python3 scripts/regression_guards.py --check
python3 scripts/regression_guards.py --list</pre></div>
<div><h2>Guard files each story adds</h2><table><thead><tr><th>Issue</th><th>File</th><th>Story</th><th>Wave</th></tr></thead><tbody>{guard_rows}</tbody></table>
<p class="foot">The legacy hotfix (#426) is on a branch without the catalog. Its tests live on that branch, and #429 checks the same incident on this engine.</p></div>
</div></section>
<section class="band" id="review" style="background:var(--alt)"><div class="wrap cols">
<div><h2>How each Codex PR lands</h2><ol>
<li>Paste one card's prompt per Codex task, and only for a wave whose gate is open.</li>
<li>Claude reviews each PR where it is, on Codex's branch, so there are no duplicate PRs. Any edit to another story's owned file is flagged on the PR.</li>
<li>Claude fixes gaps in one push per PR. An independent review then checks that exact head.</li>
<li>A PR merges only when the hosted checks are green on that head. Those checks are Build &amp; Test and Docker UI qualification, plus the acceptance lab when the story changes lab rows. A known flaky test is re-run once and reported, never pushed around. Claude records the landing on #61 and then deletes the branch.</li>
<li>The next wave starts only when Chris confirms. Tags, releases, the live team instance, runners and deploying the legacy hotfix stay with Chris.</li></ol></div>
<div><h2>When Codex must stop and say so</h2><ul>
<li>A check cannot pass without weakening, skipping or deleting a test.</li>
<li>The story needs more than an allowed call-site line in a file it does not own.</li>
<li>The story needs a schema migration it does not mention.</li>
<li>The prompt and the code disagree, for example a named function or file does not exist.</li>
<li>A gate check does not say <code>true</code>.</li>
<li>Anything would contact a real SVN server, Git host, LDAP directory or Teams channel.</li></ul>
<p>In each case Codex publishes the draft PR with the reason, and the story is re-planned instead of forced.</p></div>
</div></section>
<section class="band" id="defaults"><div class="wrap cols">
<div><h2>Defaults I took</h2><ol>{defaults}</ol></div>
<div><h2>Not in this plan</h2><table><tbody>{excluded}</tbody></table>
<h2 style="margin-top:28px">Regenerate this page</h2>
<p>The source is in <code>docs/codex/</code> on <code>{base}</code>. <code>plan.json</code> holds the waves, gates, statuses and owned files. <code>house-rules.md</code>, <code>wave-runner.md</code> and <code>stories/*.md</code> hold the prompts.</p>
<p><code>python3 docs/codex/build.py</code> checks the plan and writes <code>docs/codex/handoff.html</code>. The check makes sure each file has one owner per wave and base, and that every written story has a prompt and a <code>codex/&lt;issue&gt;-&lt;slug&gt;</code> branch. <code>--prompt 427</code> prints one story's full prompt. The page is a single file with no external fonts or scripts.</p>
<p class="foot">Updated {updated}.</p></div>
</div></section>
<script type="application/json" id="prompts">{data}</script>
<script>
{{
const prompts=JSON.parse(document.getElementById('prompts').textContent);
function fallback(text){{const t=document.createElement('textarea');t.value=text;t.setAttribute('readonly','');t.style.position='fixed';t.style.opacity='0';document.body.appendChild(t);t.select();let ok=false;try{{ok=document.execCommand('copy');}}catch(e){{ok=false;}}t.remove();return ok;}}
function show(btn,text){{let d=btn.parentElement.nextElementSibling;if(!d||d.tagName!=='DETAILS'||!d.querySelector('pre')){{d=document.createElement('details');d.innerHTML='<summary>Text to copy</summary><pre></pre>';d.querySelector('pre').textContent=text;btn.parentElement.after(d);}}d.open=true;const r=document.createRange();r.selectNodeContents(d.querySelector('pre'));const s=getSelection();s.removeAllRanges();s.addRange(r);}}
function done(btn,ok,text){{const label=btn.dataset.label;btn.textContent=ok?'Copied':'Select the text below';btn.classList.toggle('done',ok);if(!ok)show(btn,text);setTimeout(()=>{{btn.textContent=label;btn.classList.remove('done');}},2400);}}
for(const btn of document.querySelectorAll('.copy')){{btn.addEventListener('click',()=>{{const text=prompts[btn.dataset.id]||'';if(navigator.clipboard&&navigator.clipboard.writeText){{navigator.clipboard.writeText(text).then(()=>done(btn,true,text),()=>done(btn,fallback(text),text));}}else{{done(btn,fallback(text),text);}}}});}}
}}
</script>
</body></html>
"""


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", default=str(HERE / "handoff.html"))
    ap.add_argument("--check", action="store_true", help="check the plan only")
    ap.add_argument("--prompt", help="print the full prompt for one story id")
    args = ap.parse_args()
    plan, rules = load()
    errors = check(plan)
    if errors:
        print("\n".join("error: " + e for e in errors), file=sys.stderr)
        return 1
    if args.prompt:
        s = next((s for s in plan["stories"] if s["id"] == args.prompt), None)
        if not s or not has_prompt(plan, s):
            print(f"no written prompt for {args.prompt}", file=sys.stderr)
            return 1
        sys.stdout.write(prompt_for(plan, rules, s))
        return 0
    if args.check:
        print("plan ok")
        return 0
    Path(args.out).write_text(page(plan, rules), encoding="utf-8")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
