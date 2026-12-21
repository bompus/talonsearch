import { describe, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonNativeIndex } from "../packages/talonsearch/src/native.ts";

describe("TalonSearch conformance suite", () => {
  test("stemming toggle, title-weighted proximity, infix, fuzzy, ACL, facets, and snippets", () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "talon_conf_"));
    try {
      const jsonl = path.join(tmp, "docs.jsonl");
      const docs = [
        {
          id: 1,
          tenant_id: 7,
          category: "law",
          status: "active",
          year: 2025,
          code: "LAW-001",
          title: "Family Military Leave",
          body: "Military family leave coverage and deployment protections.",
        },
        {
          id: 2,
          tenant_id: 7,
          category: "law",
          status: "active",
          year: 2025,
          code: "LAW-002",
          title: "Paid Family Leave",
          body: "Registered nurses qualify for paid family leave and overtime.",
        },
        {
          id: 3,
          tenant_id: 3,
          category: "job",
          status: "archived",
          year: 2021,
          code: "MCQUEEN-03",
          title: "Registered Nurse Staffing",
          body: "Subpoena handling and expense reimbursement handbooks.",
        },
      ];
      fs.writeFileSync(jsonl, `${docs.map((d) => JSON.stringify(d)).join("\n")}\n`);

      // 1. Stemmed content index
      const eng = TalonNativeIndex.buildAndOpen(jsonl, path.join(tmp, "stemmed"), {
        schema: { stemmer: "english", min_infix_len: 2 },
        threads: 2,
      });
      try {
        // Stemming: "nurses" matches both "nurses" (doc 2) and "Nurse" (doc 3)
        expect(eng.search("nurses", { need_exact_total: true }).total_hits).toBe(2);

        // Title-weighted proximity: "Paid Family Leave" (doc 2) beats "Family Military Leave" (doc 1)
        const orRes = eng.search("family | leave", { limit: 5 });
        expect(orRes.hits[0]?.id).toBe(2);

        // Exact phrase + <mark> snippet highlight
        const phr = eng.searchStructured({
          query: { kind: "phrase", terms: ["paid", "family", "leave"], highlight_body: true },
          limit: 5,
          need_exact_total: true,
        });
        expect(phr.total_hits).toBe(1);
        expect(phr.hits[0]?.id).toBe(2);
        expect(phr.hits[0]?.snippet).toContain("<mark>");

        // Infix admin lookup on title+code
        const inf = eng.search("@(title,code) *ueen*");
        expect(inf.total_hits).toBe(1);
        expect(inf.hits[0]?.id).toBe(3);

        // Fuzzy typo tolerance
        const fuz = eng.search("reimbursment~1");
        expect(fuz.hits[0]?.id).toBe(3);

        // ACL filter + facets
        const acl = eng.search("leave", {
          filter: { tenant_id: 7, status: "active", year_min: 2024 },
          need_exact_total: true,
          need_facets: true,
        });
        expect(acl.total_hits).toBe(2);
        expect(acl.facets?.statuses).toEqual([["active", 2]]);

        // Query-time field_weights, prefix, exclusion, single-field scope, phrase slop, IN/NOT-IN, sort_by, custom snippets, explain
        const pfx = eng.search("reimb*");
        expect(pfx.hits[0]?.id).toBe(3);

        const excl = eng.search("leave -military");
        expect(excl.hits.map((h) => h.id)).toEqual([2]);

        const fieldCode = eng.search("@code mcqueen");
        expect(fieldCode.hits.map((h) => h.id)).toEqual([3]);

        const slop = eng.search('"family leave"~1');
        expect(slop.hits.map((h) => h.id)).toContain(1);

        const bodyHeavy = eng.search("leave", {
          field_weights: { title: 0, code: 0, body: 10 },
          explain: true,
          highlight_body: true,
          highlight_pre: "[[",
          highlight_post: "]]",
        });
        expect(bodyHeavy.hits.length).toBeGreaterThan(0);
        expect(bodyHeavy.hits[0]?.snippet).toContain("[[");
        expect(bodyHeavy.hits[0]?.explanation?.terms.length).toBe(1);

        const sortedAll = eng.search("", {
          filter: { tenant_ids: [3, 7], exclude_statuses: ["archived"] },
          sort_by: "id_desc",
        });
        expect(sortedAll.hits.map((h) => h.id)).toEqual([2, 1]);

        // Bare MatchAll (`""`) over zero-JSON C-ABI fast path (`talon_search_fast`)
        const fastMatchAll = eng.search("");
        expect(fastMatchAll.total_hits).toBe(3);
        expect(fastMatchAll.hits.length).toBe(3);

        // Structured JSON clamp safety: Fuzzy max_dist=255 and Phrase slop>=2^30 must not overflow/panic
        const fuzzyClamped = eng.searchStructured({
          query: { kind: "fuzzy", term: "reimbursment", max_dist: 255 },
          limit: 5,
        });
        expect(fuzzyClamped.hits.map((h) => h.id)).toContain(3);
        const slopClamped = eng.searchStructured({
          query: { kind: "phrase", terms: ["family", "leave"], slop: 0x7fff_ffff },
          limit: 5,
        });
        expect(slopClamped.hits.map((h) => h.id)).toContain(1);
      } finally {
        eng.close();
      }

      // 2. Non-stemmed exact index (`stemmer: "none"`)
      const exact = TalonNativeIndex.buildAndOpen(jsonl, path.join(tmp, "exact"), {
        schema: { stemmer: "none", min_infix_len: 2 },
        threads: 2,
      });
      try {
        // "handbook" must NOT match "handbooks" when stemming is disabled
        expect(exact.search("handbook", { need_exact_total: true }).total_hits).toBe(0);
        expect(exact.search("handbooks", { need_exact_total: true }).total_hits).toBe(1);
      } finally {
        exact.close();
      }
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});
