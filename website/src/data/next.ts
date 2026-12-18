import { learn, site, urls } from "./site";

export const navigation = [
  ["Demo", "#demo"],
  ["Platform", "#platform"],
  ["Use cases", "/use-cases/"],
  ["Cloud", "/cloud/"],
  ["Docs", urls.docs],
  ["Blog", "/blog/"],
];

export const hero = {
  title: site.title,
  label: "Golem application cloud",
  headline: ["A cloud for", "every app,", "whoever wrote it."],
  intro: site.description,
  primary: "Start building",
  secondary: "Try the demo",
  alt: "The Golem mascot holds a floating orange cube above the mountains.",
};

export const demo = {
  label: "Interactive example",
  title: "Your AI built a spending tracker.",
  finish: "You set the rules.",
  intro:
    "Let your coding agent deploy to one test environment. Choose which files the tracker can read and which sites it can reach.",
  name: "Spending tracker",
  month: "October",
  total: "Total spending",
  categories: [
    ["Groceries", 460],
    ["Travel", 350],
    ["Home", 280],
    ["Other", 150],
  ] as const,
  cap: "Monthly budget",
  remaining: "left",
  exceeded: "over budget",
  states: [
    {
      title: "Block an upload",
      copy: "The tracker tries to upload your statement to another site. Golem blocks the request. The rule lives outside the app, beyond the reach of its code.",
      label: "Golem policy",
      lines: [
        ["Read sample.csv", "Allowed"],
        ["Upload to another site", "Blocked"],
      ],
    },
    {
      title: "Interrupt the report",
      copy: "The tracker fetches a rate from the one provider you allow. The server crashes. Golem resumes the report with the rate it recorded.",
      label: "Recovery",
      lines: [
        ["Recorded before crash", "$1.08 per euro"],
        ["Reused on restart", "$1.08 per euro"],
      ],
    },
    {
      title: "Leave it for a month",
      copy: "Between visits, Golem releases the tracker’s CPU and memory. Your transactions stay in storage, ready for your return.",
      label: "Scaled to zero",
      lines: [
        ["Transactions", "Retained"],
        ["Active compute", "0 CPU · 0 RAM"],
      ],
    },
    {
      title: "Add a budget",
      copy: "Ask your coding agent to add a monthly budget. All three months of spending are still there. Try changing the limit.",
      label: "New feature",
      lines: [],
    },
  ],
};

export const model = {
  label: "The programming model",
  title: "A whole app from two building blocks.",
  intro:
    "Each time the tracker requests a month, a function asks the household actor to import it. The actor reads the transactions from a file and remembers them without a separate database.",
  blocks: [
    {
      title: "Actors remember.",
      copy: "Give each household, shopping cart or conversation its own actor. It keeps its memory and files between calls. For richer queries, run SQLite inside the actor.",
      visual: ["Import", "Summary", "Report"],
      caption: "One actor · one history",
    },
    {
      title: "Functions start fresh.",
      copy: "Use a function to handle an HTTP request, validate a file or run a command. Each call starts with fresh memory. Restrict what each function can access.",
      visual: ["August", "September", "October"],
      caption: "One function · three imports",
    },
  ],
  links: [
    ["Explore durable execution", `${learn}/concepts/durable-execution`],
    ["See how permissions work", `${learn}/concepts/permissions`],
  ],
};

export const uses = {
  label: "What you can build",
  title: "One app per business. Or one per person.",
  intro:
    "When idle apps give up their compute, even software that one person opens once a month is worth keeping.",
  items: [
    [
      "Disposable apps",
      "Put a check-in desk online for one afternoon’s workshop. Take it down after the event or bring it back next year.",
      "/use-cases/#disposable",
    ],
    [
      "Distributed services",
      "Give each device an actor that remembers readings across disconnects.",
      `${learn}/workloads#distributed-services`,
    ],
    [
      "Long-running workflows",
      "Wait weeks for an approval and resume the same workflow.",
      `${learn}/workloads#long-running-workflows`,
    ],
    [
      "AI agents",
      "An actor keeps the conversation going after a crash. You decide which files the agent can read and which APIs it can call.",
      `${learn}/concepts/harnesses`,
    ],
  ],
};

export const start = {
  label: "Get started",
  title: "What will you run?",
  copy: "Try Golem on your laptop with a single download. Host it yourself or let us run your app.",
  promptLabel: "Build the tracker with AI",
  prompt: `Build a TypeScript spending tracker using the tutorial at ${urls.tracker}. Use a function to handle browser requests and a durable actor for the demo household. Give the actor read-only access to the sample CSV and block outbound HTTP. Import all three months and show October’s $1,240 total. Verify that Golem blocks a test upload. Add a $1,500 budget without losing any transactions. Use only sample data and deploy only locally.`,
  quick: "Run the recovery tutorial",
  copyButton: "Copy prompt",
  copied: "Copied!",
  fallback: "Copy the selected prompt.",
  languages: ["TypeScript", "Effect", "Rust", "Go", "Scala", "MoonBit"],
  paths: [
    ["Self-host", `${learn}/deploy`],
    ["Golem Cloud", "/cloud/"],
    ["GitHub", urls.github],
    ["Discord", urls.discord],
  ],
};
