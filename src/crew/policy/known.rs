//! The options that frag knows of programs that only read and show. An option that is not here may write, start a program, print
//! the lines of a file as names, or take the next word for its value: `grep --group-separator -q` is no `-q`. A command with one is
//! left to the agent's own check.

use super::outside::{NUMBER, UNKNOWN, UNSET, options};

struct Known {
    names: &'static [&'static str],
    /// Letters without a value. `0` stands for a number: `head -20`.
    flags: &'static str,
    /// Letters that take the rest of the word, or the next one.
    takes: &'static str,
    /// Long names without a value, or with one behind `=` only.
    long: &'static [&'static str],
    /// Long names that take the next word without a `=`.
    values: &'static [&'static str],
}

const KNOWN: &[Known] = &[
    Known { names: &["cat"], flags: "nbsAETveu", takes: "", long: &["--number", "--number-nonblank", "--show-all", "--show-ends", "--show-tabs", "--squeeze-blank", "--show-nonprinting"], values: &[] },
    Known { names: &["head"], flags: "0qvz", takes: "nc", long: &["--quiet", "--silent", "--verbose", "--zero-terminated"], values: &["--lines", "--bytes"] },
    Known { names: &["tail"], flags: "0fFqvzr", takes: "nc", long: &["--quiet", "--silent", "--verbose", "--follow", "--retry", "--zero-terminated"], values: &["--lines", "--bytes", "--pid", "--sleep-interval"] },
    Known { names: &["wc"], flags: "lcwmL", takes: "", long: &["--lines", "--words", "--bytes", "--chars", "--max-line-length", "--total"], values: &[] },
    Known { names: &["ls", "eza"], flags: "1aAbBcCdfFgGhHiklLmnNopqQrRsStuUvxXZ@", takes: "wIT", long: &["--all", "--almost-all", "--author", "--escape", "--color", "--colour", "--directory", "--classify", "--file-type", "--full-time", "--group-directories-first", "--no-group",
        "--human-readable", "--si", "--hyperlink", "--indicator-style", "--inode", "--literal", "--numeric-uid-gid", "--hide-control-chars", "--reverse", "--recursive", "--size", "--sort", "--time", "--time-style", "--time-sort", "--time-sync", "--context", "--format", "--dereference",
        "--block-size", "--long", "--oneline", "--grid", "--across", "--tree", "--icons", "--no-icons", "--git", "--no-git", "--header", "--group", "--no-permissions", "--no-filesize", "--no-user", "--no-time", "--only-dirs", "--only-files", "--total-size", "--changed", "--modified", "--accessed", "--created"],
        values: &["--ignore", "--hide", "--width", "--tabsize", "--level", "--ignore-glob"] },
    Known { names: &["stat"], flags: "Lft", takes: "c", long: &["--dereference", "--file-system", "--terse", "--cached"], values: &["--format", "--printf"] },
    Known { names: &["cut"], flags: "nsz", takes: "bcdf", long: &["--complement", "--only-delimited", "--zero-terminated"], values: &["--bytes", "--characters", "--delimiter", "--fields", "--output-delimiter"] },
    Known { names: &["tr"], flags: "cCdst", takes: "", long: &["--complement", "--delete", "--squeeze-repeats", "--truncate-set1"], values: &[] },
    Known { names: &["nl"], flags: "p", takes: "bdfhilnsvw", long: &["--no-renumber"], values: &["--body-numbering", "--number-format", "--number-separator", "--number-width", "--starting-line-number", "--line-increment"] },
    Known { names: &["tac"], flags: "br", takes: "s", long: &["--before", "--regex"], values: &["--separator"] },
    Known { names: &["du"], flags: "0abcDhHklLmPsSx", takes: "dBt", long: &["--all", "--apparent-size", "--bytes", "--total", "--dereference", "--no-dereference", "--dereference-args", "--human-readable", "--inodes", "--si", "--separate-dirs", "--summarize", "--one-file-system", "--time", "--null"],
        values: &["--max-depth", "--block-size", "--threshold", "--exclude", "--time-style"] },
    Known { names: &["df"], flags: "ahHiklPTv", takes: "Btx", long: &["--all", "--human-readable", "--si", "--inodes", "--local", "--no-sync", "--output", "--portability", "--print-type", "--total"], values: &["--block-size", "--type", "--exclude-type"] },
    Known { names: &["cmp"], flags: "bls", takes: "in", long: &["--print-bytes", "--verbose", "--silent", "--quiet"], values: &["--ignore-initial", "--bytes"] },
    Known { names: &["comm"], flags: "0iz", takes: "", long: &["--check-order", "--nocheck-order", "--total", "--zero-terminated", "--output-delimiter"], values: &[] },
    Known { names: &["md5sum", "sha1sum", "sha256sum", "sha512sum", "cksum"], flags: "bctwz", takes: "a", long: &["--binary", "--text", "--tag", "--zero", "--check", "--quiet", "--status", "--strict", "--ignore-missing", "--warn"], values: &["--algorithm"] },
    Known { names: &["grep", "egrep", "fgrep", "zgrep"], flags: "0abcEFGhHiIlLnoPqrRsTUvVwxyzZ", takes: "efmABCdD", long: &["--extended-regexp", "--fixed-strings", "--basic-regexp", "--perl-regexp", "--ignore-case", "--no-ignore-case", "--invert-match", "--word-regexp", "--line-regexp",
        "--count", "--color", "--colour", "--files-with-matches", "--files-without-match", "--only-matching", "--quiet", "--silent", "--no-messages", "--byte-offset", "--with-filename", "--no-filename", "--line-number", "--initial-tab", "--null", "--null-data", "--text", "--recursive",
        "--dereference-recursive", "--line-buffered", "--binary", "--no-group-separator"],
        values: &["--regexp", "--file", "--max-count", "--label", "--after-context", "--before-context", "--context", "--directories", "--devices", "--include", "--exclude", "--exclude-dir", "--binary-files", "--group-separator"] },
    // `-O` opens a program.
    Known { names: &["git grep"], flags: "0aEFGhHiIlLnopPqrvwWz", takes: "efmABC", long: &["--cached", "--untracked", "--no-index", "--exclude-standard", "--no-exclude-standard", "--text", "--ignore-case", "--recursive", "--no-recursive", "--word-regexp", "--invert-match", "--full-name",
        "--extended-regexp", "--basic-regexp", "--perl-regexp", "--fixed-strings", "--line-number", "--column", "--files-with-matches", "--name-only", "--files-without-match", "--null", "--only-matching", "--count", "--color", "--no-color", "--break", "--heading", "--show-function", "--function-context",
        "--and", "--or", "--not", "--all-match", "--quiet"],
        values: &["--max-depth", "--max-count", "--threads", "--after-context", "--before-context", "--context"] },
    // `-z` starts programs, as `--pre` does.
    Known { names: &["rg"], flags: ".0abcFhHiIlLnNopPqsSuUvVwx", takes: "ABCdeEfgjmMrtT", long: &["--files", "--hidden", "--no-hidden", "--no-ignore", "--no-ignore-vcs", "--no-ignore-parent", "--no-ignore-global", "--no-ignore-dot", "--no-ignore-exclude", "--unrestricted", "--glob-case-insensitive", "--ignore-case",
        "--smart-case", "--case-sensitive", "--fixed-strings", "--line-number", "--no-line-number", "--no-heading", "--heading", "--with-filename", "--no-filename", "--files-with-matches", "--files-without-match", "--count", "--count-matches", "--include-zero", "--quiet", "--only-matching", "--invert-match",
        "--multiline", "--multiline-dotall", "--word-regexp", "--line-regexp", "--text", "--pcre2", "--pretty", "--column", "--no-column", "--vimgrep", "--json", "--stats", "--no-messages", "--trim", "--null", "--follow", "--no-follow", "--no-config", "--passthru", "--passthrough", "--type-list", "--byte-offset",
        "--no-context-separator", "--crlf", "--no-unicode", "--one-file-system", "--max-columns-preview", "--no-require-git", "--line-buffered", "--binary"],
        values: &["--regexp", "--file", "--glob", "--iglob", "--type", "--type-not", "--type-add", "--type-clear", "--max-count", "--max-depth", "--maxdepth", "--max-columns", "--max-filesize", "--after-context", "--before-context", "--context", "--replace", "--threads", "--sort", "--sortr", "--color", "--colors",
            "--encoding", "--engine", "--context-separator", "--field-match-separator", "--field-context-separator", "--path-separator", "--regex-size-limit", "--dfa-size-limit"] },
    Known { names: &["fold"], flags: "0bcs", takes: "w", long: &["--bytes", "--spaces", "--characters"], values: &["--width"] },
    Known { names: &["paste"], flags: "sz", takes: "d", long: &["--serial", "--zero-terminated"], values: &["--delimiters"] },
    Known { names: &["join"], flags: "iz", takes: "12aejotv", long: &["--ignore-case", "--check-order", "--nocheck-order", "--header", "--zero-terminated"], values: &[] },
    Known { names: &["column"], flags: "deJLntx", takes: "cEHNoORsTW", long: &["--table", "--json", "--fillrows", "--keep-empty-lines", "--table-noextreme", "--table-noheadings"],
        values: &["--separator", "--output-separator", "--table-columns", "--table-right", "--table-truncate", "--table-wrap", "--table-hide", "--table-order", "--table-name", "--output-width"] },
    Known { names: &["strings"], flags: "0afw", takes: "enost", long: &["--all", "--print-file-name", "--include-all-whitespace"], values: &["--bytes", "--radix", "--encoding", "--output-separator"] },
    Known { names: &["zcat"], flags: "fqv", takes: "", long: &["--force", "--quiet", "--verbose"], values: &[] },
    Known { names: &["pgrep"], flags: "acfAilnovwx", takes: "dgGPrstuU", long: &["--list-name", "--list-full", "--full", "--count", "--ignore-case", "--newest", "--oldest", "--inverse", "--exact", "--lightweight", "--ignore-ancestors"],
        values: &["--delimiter", "--pgroup", "--group", "--parent", "--session", "--terminal", "--euid", "--uid", "--older", "--runstates"] },
    // `-D`, `--ifdef` and the formats say how the lines are shown.
    Known { names: &["diff"], flags: "0abBcdeEilnNpPqrstTuwyZ", takes: "UCWIxSF", long: &["--brief", "--report-identical-files", "--unified", "--context", "--normal", "--ed", "--rcs", "--side-by-side", "--left-column", "--suppress-common-lines", "--show-c-function", "--expand-tabs", "--initial-tab",
        "--suppress-blank-empty", "--recursive", "--no-dereference", "--new-file", "--unidirectional-new-file", "--ignore-file-name-case", "--ignore-case", "--ignore-tab-expansion", "--ignore-trailing-space", "--ignore-space-change", "--ignore-all-space", "--ignore-blank-lines", "--strip-trailing-cr", "--text",
        "--minimal", "--speed-large-files", "--color"],
        values: &["--exclude", "--label", "--width", "--ignore-matching-lines", "--show-function-line", "--starting-file", "--horizon-lines", "--tabsize"] },
    Known { names: &["file"], flags: "0bdEhiIkLNnprs", takes: "FeP", long: &["--brief", "--dereference", "--no-dereference", "--mime", "--mime-type", "--mime-encoding", "--extension", "--keep-going", "--no-pad", "--no-buffer", "--preserve-date", "--raw", "--special-files", "--print0"], values: &["--separator", "--exclude", "--parameter"] },
    Known { names: &["uniq"], flags: "0cdDiuz", takes: "fsw", long: &["--count", "--repeated", "--all-repeated", "--group", "--ignore-case", "--unique", "--zero-terminated"], values: &["--skip-fields", "--skip-chars", "--check-chars"] },
    Known { names: &["sort"], flags: "bcCdfghiMmnrRsuVz", takes: "ktS", long: &["--ignore-leading-blanks", "--dictionary-order", "--ignore-case", "--general-numeric-sort", "--ignore-nonprinting", "--month-sort", "--human-numeric-sort", "--numeric-sort", "--random-sort", "--reverse", "--version-sort", "--check", "--debug",
        "--merge", "--stable", "--unique", "--zero-terminated"], values: &["--key", "--field-separator", "--sort", "--parallel", "--buffer-size", "--batch-size"] },
    Known { names: &["tree"], flags: "aACcdDfFghiJlnNpqQrsStuUvxX", takes: "ILP", long: &["--dirsfirst", "--filesfirst", "--noreport", "--prune", "--du", "--si", "--inodes", "--device", "--gitignore", "--ignore-case", "--matchdirs", "--metafirst", "--sort", "--timefmt", "--hintro", "--houtro"], values: &["--filelimit", "--charset"] },
    // A filter from a file can show the environment.
    Known { names: &["jq"], flags: "aCcehjMnrRsSV", takes: "", long: &["--ascii-output", "--color-output", "--compact-output", "--exit-status", "--join-output", "--monochrome-output", "--null-input", "--raw-output", "--raw-output0", "--raw-input", "--slurp", "--sort-keys", "--stream", "--stream-errors", "--seq", "--tab", "--args", "--jsonargs", "--unbuffered"], values: &["--indent"] },
    Known { names: &["date"], flags: "uR", takes: "dr", long: &["--utc", "--universal", "--iso-8601", "--rfc-email", "--rfc-3339", "--debug", "--resolution"], values: &["--date", "--reference"] },
    Known { names: &["fd"], flags: "01aFgHiIlLpqsu", takes: "cdeEjoStT", long: &["--hidden", "--no-hidden", "--no-ignore", "--no-ignore-vcs", "--no-ignore-parent", "--unrestricted", "--case-sensitive", "--ignore-case", "--glob", "--regex", "--fixed-strings", "--absolute-path", "--relative-path", "--list-details", "--follow", "--full-path", "--print0",
        "--prune", "--quiet", "--show-errors", "--one-file-system", "--strip-cwd-prefix"],
        values: &["--max-depth", "--min-depth", "--exact-depth", "--exclude", "--type", "--extension", "--size", "--changed-within", "--changed-before", "--newer", "--older", "--owner", "--color", "--threads", "--max-results", "--base-directory", "--path-separator", "--search-path", "--and", "--format"] },
    Known { names: &["bat"], flags: "0AfFnpPuL", takes: "HlmrST", long: &["--plain", "--number", "--show-all", "--force-colorization", "--list-languages", "--list-themes", "--squeeze-blank", "--diagnostic"],
        values: &["--color", "--paging", "--style", "--language", "--line-range", "--highlight-line", "--file-name", "--theme", "--tabs", "--wrap", "--decorations", "--terminal-width", "--italic-text"] },
    Known { names: &["journalctl"], flags: "0abefkmNqrx", takes: "cFgnopStUu", long: &["--no-pager", "--user", "--system", "--boot", "--follow", "--dmesg", "--list-boots", "--reverse", "--quiet", "--catalog", "--all", "--full", "--no-full", "--no-hostname", "--no-tail", "--utc", "--merge", "--pager-end", "--disk-usage", "--verify", "--header", "--fields"],
        values: &["--since", "--until", "--unit", "--user-unit", "--lines", "--output", "--output-fields", "--priority", "--facility", "--grep", "--case-sensitive", "--identifier", "--field", "--cursor", "--after-cursor"] },
    Known { names: &["objdump"], flags: "adDfFghlprRsStTvVwxzC", takes: "bEjmM", long: &["--demangle", "--disassemble", "--disassemble-all", "--file-headers", "--section-headers", "--headers", "--all-headers", "--private-headers", "--syms", "--dynamic-syms", "--reloc", "--dynamic-reloc", "--source", "--line-numbers", "--full-contents", "--no-show-raw-insn", "--no-addresses", "--wide"],
        values: &["--section", "--architecture", "--disassembler-options", "--start-address", "--stop-address", "--target"] },
    Known { names: &["readelf"], flags: "aAcCdDeghIlnrsStTuVW", takes: "pRx", long: &["--all", "--file-header", "--program-headers", "--segments", "--section-headers", "--sections", "--headers", "--syms", "--symbols", "--dyn-syms", "--notes", "--relocs", "--dynamic", "--version-info", "--wide", "--demangle"], values: &["--string-dump", "--hex-dump"] },
];

/// Tests and actions of find that only look, and the ones with a value.
const FIND: &[&str] = &["-a", "-and", "-o", "-or", "-not", "-print", "-print0", "-ls", "-prune", "-quit", "-empty", "-true", "-false", "-readable", "-writable", "-executable", "-xdev", "-mount", "-depth", "-daystart", "-follow", "-noleaf", "-nouser", "-nogroup", "-warn", "-nowarn", "-L", "-H", "-P"];
const FIND_VALUES: &[&str] = &["-name", "-iname", "-path", "-ipath", "-wholename", "-iwholename", "-regex", "-iregex", "-regextype", "-lname", "-ilname", "-type", "-xtype", "-size", "-perm", "-user", "-group", "-uid", "-gid", "-links", "-inum", "-samefile", "-fstype", "-used",
    "-mtime", "-mmin", "-ctime", "-cmin", "-atime", "-amin", "-anewer", "-cnewer", "-maxdepth", "-mindepth", "-printf", "-D"];

/// Options of the commands of git that only show.
const GIT: &[&str] = &[
    // Of `status`, `ls-files`, `ls-tree` and `check-ignore`.
    "--short", "--branch", "--porcelain", "--long", "--verbose", "--untracked-files", "--ignored", "--show-stash", "--ahead-behind", "--no-ahead-behind", "--column", "--no-column", "--renames", "--others", "--modified", "--deleted", "--stage", "--unmerged", "--killed", "--directory", "--no-empty-directory", "--exclude-standard",
    "--full-name", "--full-tree", "--error-unmatch", "--eol", "--deduplicate", "--object-only", "--non-matching", "--no-index", "--literal-pathspecs", "--ignore-submodules", "--submodule",
    // Of the changes.
    "--patch", "--unified", "--word-diff", "--word-diff-regex", "--color-words", "--color-moved", "--color-moved-ws", "--cc", "--combined-all-paths", "--binary", "--dd", "--remerge-diff", "--diff-merges", "--no-diff-merges", "--full-index", "--raw", "--patch-with-stat", "--patch-with-raw", "--compact-summary", "--minimal", "--patience",
    "--histogram", "--diff-algorithm", "--indent-heuristic", "--ignore-all-space", "--ignore-space-change", "--ignore-space-at-eol", "--ignore-blank-lines", "--ignore-cr-at-eol", "--ignore-matching-lines", "--function-context", "--inter-hunk-context", "--text", "--no-prefix", "--merge-base", "--find-copies", "--find-copies-harder",
    "--no-renames", "--break-rewrites", "--pickaxe-regex", "--pickaxe-all", "--find-object", "--check", "--base", "--ours", "--theirs", "--root", "--no-relative",
    // Of the history.
    "--show-notes", "--reflog", "--walk-reflogs", "--count", "--left-only", "--right-only", "--cherry-mark", "--objects", "--parents", "--children", "--boundary", "--ancestry-path", "--simplify-by-decoration", "--simplify-merges", "--full-history", "--sparse", "--dense", "--author-date-order", "--min-parents", "--max-parents", "--no-min-parents",
    "--no-max-parents", "--invert-grep", "--regexp-ignore-case", "--extended-regexp", "--fixed-strings", "--perl-regexp", "--basic-regexp", "--all-match", "--no-expand-tabs", "--expand-tabs", "--mailmap", "--use-mailmap", "--no-mailmap", "--clear-decorations", "--decorate-refs", "--decorate-refs-exclude", "--since-as-filter",
    "--timestamp", "--no-commit-header", "--commit-header", "--encoding", "--relative-date", "--no-graph", "--log-size", "--exclude-first-parent-only", "--summary", "--numbered", "--email", "--group", "--committer-date-is-author-date",
    // Of names, tags and lines.
    "--abbrev-ref", "--symbolic-full-name", "--symbolic", "--verify", "--show-toplevel", "--show-prefix", "--show-cdup", "--show-superproject-working-tree", "--git-dir", "--git-common-dir", "--git-path", "--absolute-git-dir", "--path-format", "--is-inside-work-tree", "--is-inside-git-dir", "--is-bare-repository", "--is-shallow-repository",
    "--default", "--always", "--dirty", "--match", "--contains", "--no-contains", "--points-at", "--merged", "--no-merged", "--sort", "--list", "--exact-match", "--candidates", "--is-ancestor", "--octopus", "--independent", "--fork-point", "--refs", "--line-porcelain", "--incremental", "--show-email", "--show-name", "--show-number", "--ignore-rev",
    "--score-debug", "--batch-check", "--include-untracked", "--only-untracked", "--human-readable", "--shell", "--omit-empty",
];
/// Letters of the same.
const GIT_LETTERS: &str = "abBcCdDeEfFghHiIkKlmMnNopPqrRsStuUvwWxyz0123456789%";

fn of(name: &str) -> Option<&'static Known> { KNOWN.iter().find(|known| known.names.contains(&name)) }

/// Options with their values, and the other words.
pub(super) type Words<'t> = (Vec<(&'t str, Option<&'t str>)>, Vec<&'t str>);

pub(super) fn is_known(name: &str) -> bool { of(name).is_some() }

/// The options of a command and its other words. None if frag does not know one of its options.
pub(super) fn known<'t>(name: &str, rest: &[&'t str]) -> Option<Words<'t>> {
    let own = of(name)?;
    let (mut options, mut others, mut words) = (Vec::new(), Vec::new(), rest.iter().copied());
    while let Some(word) = words.next() {
        if word == "--" { others.extend(words); break; }
        if word.starts_with("--") {
            let (long, value) = word.split_once('=').map_or((word, None), |(name, value)| (name, Some(value)));
            // The only ones with two values.
            if name == "jq" && matches!(long, "--arg" | "--argjson") { words.next()?; options.push((long, words.next())); continue; }
            let takes = own.values.contains(&long);
            if !takes && !own.long.contains(&long) { return None; }
            options.push((long, if takes && value.is_none() { Some(words.next()?) } else { value }));
            continue;
        }
        let Some(letters) = word.strip_prefix('-').filter(|letters| !letters.is_empty()) else { others.push(word); continue };
        let mut at = 0;
        while let Some(letter) = letters[at..].chars().next() {
            let end = at + letter.len_utf8();
            let (short, joined) = (&letters[at..end], &letters[end..]);
            at = end;
            if own.takes.contains(letter) { options.push((short, Some(if joined.is_empty() { words.next()? } else { joined }))); break; }
            // `date -Iseconds`
            if name == "date" && letter == 'I' { break; }
            // A number that only the shell knows.
            if letter == UNKNOWN && joined.starts_with([NUMBER, UNSET]) && own.flags.contains('0') { at += 1; continue; }
            if !own.flags.contains(if letter.is_ascii_digit() && !own.flags.contains(letter) { '0' } else { letter }) { return None; }
            options.push((short, None));
        }
    }
    Some((options, others))
}

/// The same with all options, also those that frag does not know.
pub(super) fn loosely<'t>(name: &str, rest: &[&'t str]) -> Words<'t> {
    let own = of(if name == "ag" { "rg" } else { name });
    options(rest, own.map_or("", |own| own.takes), own.map_or(&[], |own| own.values))
}

/// Whether find only looks.
pub(super) fn finds(rest: &[&str]) -> bool {
    let mut words = rest.iter().copied();
    while let Some(word) = words.next().filter(|word| !word.is_empty()) {
        if FIND_VALUES.contains(&word) || word.starts_with("-newer") { if words.next().is_none() { return false; } }
        else if word.starts_with('-') && !FIND.contains(&word) && !word.strip_prefix("-O").is_some_and(|level| level.bytes().all(|b| b.is_ascii_digit())) { return false; }
    }
    true
}

/// Whether frag knows the options of a command of git that shows something. `others`: more that it knows.
pub(super) fn shows_in_git(verb: &str, words: &[&str], others: &[&[&str]]) -> bool {
    if verb == "grep" { return known("git grep", words).is_some(); }
    words.iter().take_while(|word| **word != "--").filter(|word| word.starts_with('-') && word.len() > 1).all(|word| {
        if word.starts_with("--") {
            let name = word.split('=').next().unwrap_or(word);
            return GIT.contains(&name) || others.iter().any(|own| own.contains(&name));
        }
        // Their value can stand in the same word.
        word[1..].starts_with(['S', 'G', 'L']) || word[1..].chars().all(|letter| GIT_LETTERS.contains(letter))
    })
}
