// Put alternatives in separate files so one surviving branch cannot mask a
// missing index candidate. Keep the CR, blank line and unterminated last line.
pub const FILES: &[(&str, &str)] = &[
    ("a", "needle\nneedle\r\n\nasync\ndef\n"),
    ("b", "x\nKiloEND\nkiloend\nA+B[1]\naaab1\n"),
    ("c", "let x = rare_handler(a);\npre00post\n"),
    ("d", "return legacy_hook(x);\npreGGpost\npreFFpost"),
    ("e", ""),
    ("events.log", EVENT_LOG),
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
    Case {
        flags: &["-F", "-i"],
        pattern: "a+b[1]",
        expected: &["b:4:A+B[1]\n"],
    },
];
