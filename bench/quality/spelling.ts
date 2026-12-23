// Other spellings of a word, as people write them: other forms, typos, and small helpers.

/** Words too common to be typical for a document. */
export const COMMON = new Set(
  `a about above across after again against all almost along already also although always am among an
  and another any anyone anything are aren around as at away back be became because become been before
  behind being below between both but by came can cannot could couldn did didn do does doesn doing don
  done down during each either else enough etc even ever every everyone everything few first for from
  further get gets getting give given go goes going gone got had hadn has hasn have haven having he her
  here hers herself him himself his how however i if in instead into is isn it its itself just keep know
  last least less let like ll look made make makes making many may maybe me might mine more most much
  must my myself need needs neither never new no nor not nothing now of off often on once one only onto
  or other others our ours ourselves out over own per perhaps please possible put quite rather re really
  right said same say says see seem seems seen several shall she should shouldn since so some someone
  something sometimes soon still such sure take taken than thank thanks that the their theirs them
  themselves then there therefore these they thing things think this those though through thus to
  together too toward towards tried try trying two under until up upon us use used uses using ve very
  via want wants was wasn way ways we well went were weren what whatever when where whether which while
  who whole whom whose why will with within without won would wouldn yes yet you your yours yourself`
    .split(/\s+/)
    .filter(Boolean),
);

const set = (words: string) => new Set(words.split(" "));

// Where the usual spelling rules would give another word, such as `past` for `pasted`. Before `ed` or `ing`:
const WITH_E = set(
  "agre arrang bath breath challeng chang cloth creat cring decre disagre exchang fre guarante guid hast " +
    "hing loung past plung rang recreat rout sooth tast unit wast",
);
const DOUBLE = set("add egg err");
const NO_VERB = set("anyth ceil even everyth herr hundr noth ragg rugg secret sever someth wick");
// The same before `es`, `ed` and `ing`:
const CHE = set("ach avalanch cach headach mustach nich");
const ENDS_IN_S = set("alias atlas bias bus canvas gas lens");
// Without an ending, although they look as if they had one.
const NO_PLURAL = set("lens news series species theses");
// Forms that no rule about their letters gets right.
const ODD = new Map([["singed", ["singe"]]]);

/** One group of vowels, so one syllable. */
const isShort = (stem: string) =>
  /^(?:y|[^aeiouy])*[aeiouy]+[^aeiouy]*$/.test(stem.replace("qu", "q"));

/** What `stem` with `ed` or `ing` can be a form of: `rate` for `rat`, `plan` for `plann`. */
function verbs(stem: string): string[] {
  const e = `${stem}e`;
  if (stem.length < 3 || NO_VERB.has(stem) || !/[aeiouy]/.test(stem)) {
    return [];
  }
  if (
    WITH_E.has(stem) ||
    CHE.has(stem) ||
    (/(?:[cuvz]|[^n]g|[iu]at|[^aeiourwyl]l)$/.test(stem) && !/(.)\1$/.test(stem))
  ) {
    return [e];
  }
  if (/([^aeiouy])\1$/.test(stem)) {
    const single = stem.slice(0, -1);
    if (DOUBLE.has(stem) || /[sfz]$/.test(stem) || (stem.endsWith("l") && isShort(stem))) {
      return [stem];
    }
    return stem.endsWith("l") ? [stem, single] : [single];
  }
  if (stem.endsWith("s")) {
    return !isShort(stem) && /(?:us|ias)$/.test(stem) ? [stem, e] : [e];
  }
  if (/[^e]e$/.test(stem)) {
    return [];
  }
  // One vowel between consonants: a short word would have doubled the last letter. A longer one may not.
  if (/[^aeiouy][aeiouy][^aeiouywx]$/.test(stem.replace("qu", "q"))) {
    return isShort(stem) ? [e] : [stem, e];
  }
  return [stem];
}

/** What a word that ends in `s` can be the plural of. */
function singulars(word: string): string[] {
  const [one, two] = [word.slice(0, -1), word.slice(0, -2)];
  if (word.length < 4 || NO_PLURAL.has(word) || /(?:us|is|ss)$/.test(word)) {
    return [];
  }
  if (word.endsWith("ies")) {
    return word.length > 4 ? [`${word.slice(0, -3)}y`, one] : [one];
  }
  if (word.endsWith("zzes")) {
    return [two, two.slice(0, -1)];
  }
  if (word.endsWith("oes")) {
    return [one, two];
  }
  if (word.endsWith("ches")) {
    return [CHE.has(two) ? one : two];
  }
  if (/(?:ss|x|sh)es$/.test(word) || ENDS_IN_S.has(two)) {
    return [two];
  }
  return two.endsWith("us") && !isShort(two) ? [one, two] : [one];
}

/** The words that `word` can be a plural or tense form of, by the usual spelling rules. */
function basesOf(word: string): string[] {
  const odd = ODD.get(word);
  if (odd) {
    return odd;
  }
  if (word.endsWith("s")) {
    return singulars(word);
  }
  if (/..ied$/.test(word)) {
    return [`${word.slice(0, -3)}y`];
  }
  const stem = /^(.+)(?:ed|ing)$/.exec(word)?.[1];
  return stem ? verbs(stem) : [];
}

/** Plural and tense forms by the usual spelling rules, without common words. Not all of them are words. */
export function regularForms(word: string): string[] {
  const out = new Set<string>();
  for (const base of [word, ...basesOf(word)]) {
    out.add(base);
    const short = base.slice(0, -1);
    const stems = [base, base + (base.at(-1) ?? ""), short, `${short}i`];
    for (const form of [...stems.flatMap((s) => [`${s}ed`, `${s}ing`, `${s}es`]), `${base}s`]) {
      if (basesOf(form).includes(base)) {
        out.add(form);
      }
    }
  }
  out.delete(word);
  return [...out].filter((form) => !COMMON.has(form));
}

const IRREGULAR = `analysis analyses|begin began begun|break broke broken|bring brought|build built|
  buy bought|catch caught|child children|choose chose chosen|criterion criteria|deal dealt|draw drew drawn|
  drive drove driven|eat ate eaten|fall fell fallen|feel felt|fight fought|find found|foot feet|
  forget forgot forgotten|freeze froze frozen|grow grew grown|hear heard|hide hid hidden|hold held|
  hypothesis hypotheses|index indices|keep kept|knife knives|leaf leaves|leave left|lend lent|life lives|
  lose lost|man men|matrix matrices|mean meant|meet met|mouse mice|pay paid|person people|
  phenomenon phenomena|ride rode ridden|rise rose risen|run ran|sell sold|send sent|shoot shot|
  sleep slept|speak spoke spoken|spend spent|stand stood|steal stole stolen|swim swam swum|
  teach taught|tell told|thesis theses|tooth teeth|understand understood|vertex vertices|wear wore worn|wife wives|
  win won|woman women|write wrote written`
  .split("|")
  .map((group) => group.trim().split(/\s+/));

/** Forms that no spelling rule gives, such as `children` for `child`. */
export function irregularForms(word: string): string[] {
  return IRREGULAR.filter((g) => g.includes(word)).flatMap((g) => g.filter((w) => w !== word));
}

/** The word and every form of it that this file knows. */
export function family(word: string): string[] {
  return [...new Set([word, ...regularForms(word), ...irregularForms(word)])];
}

const KEYS = ["qwertyuiop", "asdfghjkl", "zxcvbnm"];

/** The letters next to `letter` on an English keyboard. */
export function neighbors(letter: string): string[] {
  const row = KEYS.findIndex((r) => r.includes(letter));
  const at = KEYS[row]?.indexOf(letter) ?? 0;
  return [
    KEYS[row]?.[at - 1],
    KEYS[row]?.[at + 1],
    KEYS[row - 1]?.[at],
    KEYS[row - 1]?.[at + 1],
    KEYS[row + 1]?.[at - 1],
    KEYS[row + 1]?.[at],
  ].filter((k) => k !== undefined);
}

export type Typo = "swapped" | "missing" | "doubled" | "neighbor";
export const TYPOS: Typo[] = ["swapped", "missing", "doubled", "neighbor"];

/** One typo in `word` at letter `at`, or `undefined` where it would change nothing. */
export function typo(word: string, kind: Typo, at: number, pick: number): string | undefined {
  const letter = word[at] ?? "";
  const next = word[at + 1] ?? "";
  const head = word.slice(0, at);
  switch (kind) {
    case "swapped":
      return next && next !== letter ? head + next + letter + word.slice(at + 2) : undefined;
    case "missing":
      return head + word.slice(at + 1);
    case "doubled":
      return head + letter + word.slice(at);
    case "neighbor": {
      const near = neighbors(letter);
      return near.length > 0 ? head + near[pick % near.length] + word.slice(at + 1) : undefined;
    }
  }
}
