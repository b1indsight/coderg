// Put alternatives in separate files so one surviving branch cannot mask a
// missing index candidate. Keep the CR, blank line and unterminated last line.
pub const FILES: &[(&str, &str)] = &[
    ("a", "needle\nneedle\r\n\nasync\ndef\n"),
    ("b", "x\nKiloEND\nkiloend\nA+B[1]\naaab1\n"),
    ("c", "let x = rare_handler(a);\npre00post\n"),
    ("d", "return legacy_hook(x);\npreGGpost\npreFFpost"),
    ("e", ""),
    ("events.log", EVENT_LOG),
    ("words.log", "tag=ready\ntag=readyish\n"),
    ("codes.log", "42\n420\n"),
    (
        "paths",
        "src/lib.rs\nsrc/api/v2/mod.rs\nsrc/.rs\nsrc/libXrs\nsrc/lib.rs.bak\nlib.rs\n",
    ),
    (
        "tokens",
        "cache\ncache_hit\nprecache\ncache-cache\n缓存cache\ncache\n",
    ),
    ("plain", "sync\n"),
    (
        "repeats",
        "pre-sync\npre-pre-sync\npre-pre-pre-sync\npre-sync!\n",
    ),
    ("read.log", "GET /users/17 OK\nGET /users/xx OK\n"),
    ("write.log", "PUT /orders/8 OK\nPUT /orders/8 ERR\n"),
    ("ids", "id:42\nid:٤٢\nid:AB\nid:BE\nid:xy\nid:猫狗\nid:Δλ\n"),
    // Keep the right-only D in [A-C~~B-D] isolated from the left-only A.
    ("ids-right", "id:DA\n"),
    (
        "config",
        "  Key\t= \"fast\"\nkey='safe'\nKEY=\"SAFE\"\nkey=unsafe\n",
    ),
    ("symbols", "$5.00 (net)\nC:\\src\\lib.rs\n"),
];

pub const EVENT_LOG: &str = "quiet\nFatal\nErrorCode\nWarning\nError";
pub const EVENTS: &str = r"^(?:Error|Warning|Fatal)$";
pub const HANDLERS: &str = r"\w+\s*=\s*rare_handler\(.*|\s*return\s+legacy_hook\(.+";

pub struct Case {
    pub flags: &'static [&'static str],
    pub pattern: &'static str,
    pub expected: &'static [&'static str],
}

pub const CASES: &[Case] = &[
    Case {
        flags: &[],
        pattern: EVENTS,
        expected: &[
            "events.log:2:Fatal\n",
            "events.log:4:Warning\n",
            "events.log:5:Error\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"^(?:needle|x)$",
        expected: &["a:1:needle\n", "b:1:x\n"],
    },
    Case {
        flags: &[],
        pattern: r"^(?:needle)?$",
        expected: &["a:1:needle\n", "a:3:\n"],
    },
    Case {
        flags: &[],
        pattern: r"^needle$",
        expected: &["a:1:needle\n"],
    },
    Case {
        flags: &[],
        pattern: r"^needle\r?$",
        expected: &["a:1:needle\n", "a:2:needle\r\n"],
    },
    Case {
        flags: &[],
        pattern: r"^async\s+def$",
        expected: &[],
    },
    Case {
        flags: &[],
        pattern: HANDLERS,
        expected: &[
            "c:1:let x = rare_handler(a);\n",
            "d:1:return legacy_hook(x);\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"^pre[0-9A-F]{2}post$",
        expected: &["c:2:pre00post\n", "d:3:preFFpost\n"],
    },
    Case {
        flags: &["-i"],
        pattern: r"^kiloend$",
        expected: &["b:2:KiloEND\n", "b:3:kiloend\n"],
    },
    Case {
        flags: &[],
        pattern: r"^(?i:kilo)(?-i:END)$",
        expected: &["b:2:KiloEND\n"],
    },
    // A blank line has a record, but an empty file has none. CR remains searchable.
    Case {
        flags: &[],
        pattern: r"^$",
        expected: &["a:3:\n"],
    },
    Case {
        flags: &[],
        pattern: r"^needle.$",
        expected: &["a:2:needle\r\n"],
    },
    Case {
        flags: &[],
        pattern: r"\Apre\D{2}post\z",
        expected: &["d:2:preGGpost\n", "d:3:preFFpost\n"],
    },
    // Broad classes and long folded identifiers can exceed the literal expansion budget.
    Case {
        flags: &[],
        pattern: r"^pre[0-9A-Z]{2}post$",
        expected: &["c:2:pre00post\n", "d:2:preGGpost\n", "d:3:preFFpost\n"],
    },
    Case {
        flags: &["-i"],
        pattern: r".*\b(?:RARE_HANDLER|LEGACY_HOOK)\(\w+\).*",
        expected: &[
            "c:1:let x = rare_handler(a);\n",
            "d:1:return legacy_hook(x);\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"(?i)^\w+.*RARE_HANDLER.*;$",
        expected: &["c:1:let x = rare_handler(a);\n"],
    },
    // An optional label must not hide a short value in another file.
    Case {
        flags: &[],
        pattern: r"^(?:tag=)?(?:ready|[0-9]{2})$",
        expected: &["words.log:1:tag=ready\n", "codes.log:1:42\n"],
    },
    Case {
        flags: &[],
        pattern: r"^tag=[0-9]{2}$",
        expected: &[],
    },
    Case {
        flags: &[],
        pattern: r"^(?:tag=ready|)$",
        expected: &["a:3:\n", "words.log:1:tag=ready\n"],
    },
    // Match complete path components, including zero or several directories.
    Case {
        flags: &[],
        pattern: r"^src/(?:[^/]+/)*([a-z]+)\.rs$",
        expected: &["paths:1:src/lib.rs\n", "paths:2:src/api/v2/mod.rs\n"],
    },
    Case {
        flags: &[],
        pattern: r"^src/.*?\.rs$",
        expected: &[
            "paths:1:src/lib.rs\n",
            "paths:2:src/api/v2/mod.rs\n",
            "paths:3:src/.rs\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"(?:^|/)lib\.rs$",
        expected: &["paths:1:src/lib.rs\n", "paths:6:lib.rs\n"],
    },
    Case {
        flags: &[],
        pattern: r"^C:\\src\\lib\.rs$",
        expected: &["symbols:2:C:\\src\\lib.rs\n"],
    },
    Case {
        flags: &[],
        pattern: r"^\$\d+\.\d{2} \(net\)$",
        expected: &["symbols:1:$5.00 (net)\n"],
    },
    Case {
        flags: &[],
        pattern: r"^A\x2BB\[1\]$",
        expected: &["b:4:A+B[1]\n"],
    },
    // Two occurrences on one line produce one record. Equal lines keep their own numbers.
    Case {
        flags: &[],
        pattern: r"\bcache\b",
        expected: &[
            "tokens:1:cache\n",
            "tokens:4:cache-cache\n",
            "tokens:6:cache\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"(?-u:\bcache\b)",
        expected: &[
            "tokens:1:cache\n",
            "tokens:4:cache-cache\n",
            "tokens:5:缓存cache\n",
            "tokens:6:cache\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"\Bcache\b",
        expected: &["tokens:3:precache\n", "tokens:5:缓存cache\n"],
    },
    Case {
        flags: &[],
        pattern: r"\bcache\B",
        expected: &["tokens:2:cache_hit\n"],
    },
    // Repetition minima determine whether the inner capture is required.
    Case {
        flags: &[],
        pattern: r"^(?P<action>(pre-){0,2}sync)$",
        expected: &[
            "plain:1:sync\n",
            "repeats:1:pre-sync\n",
            "repeats:2:pre-pre-sync\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"^((pre-){2,}sync)$",
        expected: &["repeats:2:pre-pre-sync\n", "repeats:3:pre-pre-pre-sync\n"],
    },
    Case {
        flags: &[],
        pattern: r"^(?:pre-)+?sync!$",
        expected: &["repeats:4:pre-sync!\n"],
    },
    Case {
        flags: &[],
        pattern: r"^(?:pre-)*sync$",
        expected: &[
            "plain:1:sync\n",
            "repeats:1:pre-sync\n",
            "repeats:2:pre-pre-sync\n",
            "repeats:3:pre-pre-pre-sync\n",
        ],
    },
    // A union needs both interior literals, even with no fixed prefix or suffix.
    Case {
        flags: &[],
        pattern: r"^\w+\s+/users/\d+\s+\w+$|^\w+\s+/orders/\d+\s+\w+$",
        expected: &[
            "read.log:1:GET /users/17 OK\n",
            "write.log:1:PUT /orders/8 OK\n",
            "write.log:2:PUT /orders/8 ERR\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"^(?:GET|PUT) /(?:users|orders)/[0-9]+ OK$",
        expected: &[
            "read.log:1:GET /users/17 OK\n",
            "write.log:1:PUT /orders/8 OK\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"^(?:\S+ /users/\d+ \S+|\d+)$",
        expected: &[
            "codes.log:1:42\n",
            "codes.log:2:420\n",
            "read.log:1:GET /users/17 OK\n",
        ],
    },
    Case {
        flags: &["-i"],
        pattern: r"^\w+ /[a-z]+/[[:digit:]]+ (?:ok|err)$",
        expected: &[
            "read.log:1:GET /users/17 OK\n",
            "write.log:1:PUT /orders/8 OK\n",
            "write.log:2:PUT /orders/8 ERR\n",
        ],
    },
    Case {
        flags: &["-i"],
        pattern: r"^\w+\s+/ORDERS/\d+\s+(?-i:ERR|ok)$",
        expected: &["write.log:2:PUT /orders/8 ERR\n"],
    },
    // Unicode and ASCII digit classes differ on the same two-codepoint value.
    Case {
        flags: &[],
        pattern: r"^id:\d{2}$",
        expected: &["ids:1:id:42\n", "ids:2:id:٤٢\n"],
    },
    Case {
        flags: &[],
        pattern: r"^id:(?-u:\d{2})$",
        expected: &["ids:1:id:42\n"],
    },
    Case {
        flags: &[],
        pattern: r"^id:\p{Han}{2}$",
        expected: &["ids:6:id:猫狗\n"],
    },
    Case {
        flags: &[],
        pattern: r"^id:\p{Greek}\p{Ll}$",
        expected: &["ids:7:id:Δλ\n"],
    },
    Case {
        flags: &[],
        pattern: r"^id:[\p{L}&&\p{ASCII}]+$",
        expected: &[
            "ids:3:id:AB\n",
            "ids:4:id:BE\n",
            "ids:5:id:xy\n",
            "ids-right:1:id:DA\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r"^id:[A-Z--[AEIOU]][A-Z]$",
        expected: &["ids:4:id:BE\n", "ids-right:1:id:DA\n"],
    },
    Case {
        flags: &[],
        pattern: r"^id:[A-C~~B-D][[:upper:]]$",
        expected: &["ids:3:id:AB\n", "ids-right:1:id:DA\n"],
    },
    Case {
        flags: &[],
        pattern: r"^id:\P{ASCII}{2}$",
        expected: &["ids:2:id:٤٢\n", "ids:6:id:猫狗\n", "ids:7:id:Δλ\n"],
    },
    Case {
        flags: &[],
        pattern: r"^id:\x{732B}.$",
        expected: &["ids:6:id:猫狗\n"],
    },
    // Match quoted values with independent quote classes and scoped flags.
    Case {
        flags: &[],
        pattern: r#"(?i)^\s*key\s*=\s*["'](?:fast|safe)["']$"#,
        expected: &[
            "config:1:  Key\t= \"fast\"\n",
            "config:2:key='safe'\n",
            "config:3:KEY=\"SAFE\"\n",
        ],
    },
    Case {
        flags: &[],
        pattern: r#"(?x) ^ [\t\x20]* (?i:key) \s* = \s* ["'] (fast|safe) ["'] $"#,
        expected: &["config:1:  Key\t= \"fast\"\n", "config:2:key='safe'\n"],
    },
    Case {
        flags: &[],
        pattern: r"^key=\W*(?:un)?safe$",
        expected: &["config:4:key=unsafe\n"],
    },
    // Fixed mode must treat the quantifier and brackets as ordinary bytes.
    Case {
        flags: &[],
        pattern: r"^a+b[1]$",
        expected: &["b:5:aaab1\n"],
    },
    Case {
        flags: &["-F", "-i"],
        pattern: "a+b[1]",
        expected: &["b:4:A+B[1]\n"],
    },
];
