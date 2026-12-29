// Deterministic Protocol v2 search corpus generator shared by bench/run.ts (200K)
// and bench/scaling.ts (200K -> 10M), matching the corpus of the 12-engine comparison
// (127.17 MB JSONL, seed 20261220).
import fs from "node:fs";

const CATEGORIES = [
  "policy",
  "handbook",
  "job",
  "incident",
  "form",
  "memo",
  "guide",
  "benefit",
] as const;

const STATES = [
  "California",
  "Washington",
  "Oregon",
  "Texas",
  "Colorado",
  "Nevada",
  "Arizona",
  "Utah",
  "Idaho",
  "Montana",
  "New York",
  "Illinois",
  "Florida",
  "Georgia",
  "Virginia",
  "Ohio",
] as const;

const DEPTS = [
  "Nursing",
  "Clinical Operations",
  "Human Resources",
  "Payroll",
  "Facilities",
  "Compliance",
  "Information Technology",
  "Finance",
  "Scheduling",
  "Patient Intake",
] as const;

const TOPICS = [
  {
    key: "overtime",
    title: "Overtime Compensation",
    body: "Non-exempt staff working beyond forty hours per week qualify for overtime calculation and supervisor pre-approval.",
  },
  {
    key: "fmla",
    title: "Family Medical Leave FMLA",
    body: "Eligible employees may request unpaid job-protected family leave under federal FMLA rules after twelve months of service.",
  },
  {
    key: "pfl",
    title: "Paid Family Leave Program",
    body: "State paid family leave provides partial wage replacement during bonding, caregiving, or qualifying medical recovery periods.",
  },
  {
    key: "nurse",
    title: "Registered Nurse Staffing",
    body: "Each registered nurse maintains active licensure; nurses complete annual clinical competencies while nursing leads audit shifts.",
  },
  {
    key: "handbook",
    title: "Employee Handbook Revision",
    body: "This employee handbook outlines workplace expectations, dress code, attendance standards, and annual acknowledgement steps.",
  },
  {
    key: "writeup",
    title: "Disciplinary Write Up Procedure",
    body: "Managers document coaching conversations before issuing a formal write up or performance improvement plan.",
  },
  {
    key: "reimburse",
    title: "Expense Reimbursement Guidelines",
    body: "Submit itemized receipts within thirty days for travel, mileage, and licensing reimbursement approval through payroll.",
  },
  {
    key: "attendance",
    title: "Attendance and Punctuality Policy",
    body: "Consistent attendance supports clinical continuity; report unplanned absences two hours prior to shift start.",
  },
  {
    key: "onboarding",
    title: "New Hire Onboarding Checklist",
    body: "Complete direct deposit, tax withholding, badge provisioning, and safety orientation during the first week.",
  },
  {
    key: "safety",
    title: "Workplace Ergonomic Safety",
    body: "Report hazards immediately and request an ergonomic workstation evaluation when adjusting clinical or office desks.",
  },
  {
    key: "benefits",
    title: "Health and Dental Benefits",
    body: "Open enrollment occurs each autumn for medical, dental, vision, and retirement contribution elections.",
  },
  {
    key: "payroll",
    title: "Biweekly Payroll Processing",
    body: "Timecards lock Monday morning so payroll administrators can verify differentials, deductions, and direct deposits.",
  },
  {
    key: "termination",
    title: "Offboarding and Termination Steps",
    body: "Final wages, COBRA notices, equipment return, and access revocation follow statutory state timelines.",
  },
  {
    key: "training",
    title: "Annual Compliance Training",
    body: "All team members finish HIPAA privacy, cybersecurity awareness, and harassment prevention modules every year.",
  },
  {
    key: "schedule",
    title: "Shift Scheduling and Callouts",
    body: "Published rosters cover four-week blocks with self-service swap requests approved by department coordinators.",
  },
  {
    key: "privacy",
    title: "Records Retention and Confidentiality",
    body: "Personnel files remain restricted to authorized administrators with audit logging on every export or edit.",
  },
] as const;

const FILLER_SENTENCES = [
  "Review the updated guidance with your department supervisor before applying exceptions to active schedules.",
  "All revisions take effect on the first day of the next fiscal quarter unless superseded by state regulation.",
  "Keep signed copies archived in the central document repository for compliance inspections and internal audits.",
  "Questions regarding eligibility, documentation, or regional policy differences should be routed to administration.",
  "Standardized templates ensure consistent tracking across clinics, branch offices, and remote support teams.",
  "Periodic reviews verify that published procedures match current labor statutes and operational workflows.",
] as const;

const SURNAMES = [
  "Miller",
  "Johnson",
  "Martinez",
  "Chen",
  "Patel",
  "Nguyen",
  "Brooks",
  "Gomez",
  "Kim",
  "Carter",
  "Murphy",
  "Reed",
  "Bailey",
  "Cooper",
  "Foster",
  "Bennett",
] as const;

const INFIX_TOKENS = ["Queen", "McQueen", "Subqueen", "Squeegee", "Greenwood"] as const;

function createRng(seed: number): () => number {
  let s = seed >>> 0;
  return () => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = Math.imul(s ^ (s >>> 15), 1 | s);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** What the fields of these documents are, for TalonSearch. */
export const CORPUS_FIELDS = {
  tenant_id: "customer",
  status: "filter",
  year: "number",
  category: "filter",
  code: "code",
  title: "title",
  body: "text",
} as const;

/** The same without a customer, as in most installations. */
export const { tenant_id: _, ...PLAIN_FIELDS } = CORPUS_FIELDS;

export type Filter = { tenant_id?: number; status?: string; year?: { min: number } };

const STATUSES = ["active", "draft", "archived"];
const YEARS = [2018, 2020, 2022, 2024, 2026];

/** What the rows of a filter filter by. A row is the mean of all its searches, because a single value can be fast or
 * slow by chance: where its documents begin in a list decides how much of the list is read. */
export const FILTERS = {
  customer: Array.from({ length: 20 }, (__, i) => {
    return { tenant_id: i + 1, status: "active", year: { min: 2023 } };
  }),
  // These are for documents without a customer.
  status: STATUSES.map((status) => ({ status })),
  status_and_year: STATUSES.flatMap((status) => YEARS.map((min) => ({ status, year: { min } }))),
  year: YEARS.map((min) => ({ year: { min } })),
};

export function generateProtocolV2Corpus(
  jsonlPath: string,
  count: number,
  { seed = 20261220, hasCustomer = true } = {},
): number {
  const rng = createRng(seed);
  const pick = <T>(arr: readonly T[]): T => arr[Math.floor(rng() * arr.length)]!;

  const fd = fs.openSync(jsonlPath, "w");
  const chunk: string[] = [];
  const FLUSH_EVERY = 4000;
  try {
    for (let id = 1; id <= count; id++) {
      const tenantId = (id % 20) + 1;
      const cat = CATEGORIES[Math.floor(rng() * CATEGORIES.length)]!;
      const rStatus = rng();
      const status = rStatus < 0.8 ? "active" : rStatus < 0.95 ? "draft" : "archived";
      const year = 2017 + Math.floor(rng() * 10);
      const state = pick(STATES);
      const dept = pick(DEPTS);
      const primary = pick(TOPICS);
      const secondary = pick(TOPICS);
      const surname = pick(SURNAMES);

      let codePrefix = "DOC";
      let extraTitle = "";
      if (rng() < 0.0025) {
        const tok = INFIX_TOKENS[id % 3]!;
        codePrefix = tok.toUpperCase();
        extraTitle = ` (${tok})`;
      } else if (cat === "job") {
        codePrefix = "JOB";
      } else if (cat === "policy") {
        codePrefix = "POL";
      }

      const code = `${codePrefix}-${year}-${String(id).padStart(6, "0")}`;
      const title = `${state} ${primary.title} - ${dept} ${cat}${extraTitle} [${surname}]`;

      const sentences: string[] = [
        primary.body,
        secondary.key !== primary.key ? secondary.body : pick(FILLER_SENTENCES),
        pick(FILLER_SENTENCES),
        pick(FILLER_SENTENCES),
      ];
      if (rng() < 0.002) {
        sentences.push(
          "Legal counsel must verify every subpoena and court order prior to releasing employee records.",
        );
      }
      const body = sentences.join(" ");
      chunk.push(
        `${JSON.stringify({
          id,
          ...(hasCustomer && { tenant_id: tenantId }),
          category: cat,
          status,
          year,
          code,
          title,
          body,
        })}\n`,
      );
      if (chunk.length >= FLUSH_EVERY) {
        fs.writeSync(fd, chunk.join(""));
        chunk.length = 0;
      }
    }
    if (chunk.length > 0) {
      fs.writeSync(fd, chunk.join(""));
    }
  } finally {
    fs.closeSync(fd);
  }
  return fs.statSync(jsonlPath).size;
}
