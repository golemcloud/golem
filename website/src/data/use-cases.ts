import { learn } from "./site";

export const meta = {
  title: "Use cases — What you can build on Golem",
  description:
    "Run disposable apps, personal software, distributed services, AI workflows and agents on Golem. See what each app remembers, what it can access and how it recovers.",
};

export const hero = {
  eyebrow: "Use cases",
  heading: "Build for a day.",
  finish: "Or a decade.",
  lead: "Run a throwaway app your AI just wrote or a service that thousands of devices depend on. Choose what each app can read, change and share. Golem enforces your rules and keeps the work going across failures.",
};

export const cases = [
  {
    id: "disposable",
    label: "Disposable apps",
    title: "A check-in desk for a single afternoon.",
    story:
      "You vibe-code an app for Saturday’s workshop. You have an hour to get it online and no time to audit every line. The app needs a guest list, and your company directory is off limits.",
    design:
      "Give it a list of ticket codes for this event. Keep directory credentials out of the app and deny outbound network access. A single actor remembers which tickets were scanned, even if the server restarts. After the event, take the route offline and delete the data when you’re done.",
    caption: "Saturday workshop · Check-in",
    events: [
      ["Scan ticket 104", "Checked in"],
      ["Access directory", "Blocked"],
      ["Rescan after restart", "Already used"],
    ],
    action: "Set limits on generated code",
    href: learn + "/concepts/permissions",
  },
  {
    id: "personal",
    label: "Personal apps",
    title: "Keep a private app that runs once a month.",
    story:
      "Your AI writes a spending tracker you open once a month. It needs your statements. It has no business sending them anywhere.",
    design:
      "A function passes the selected month to a household actor. Let the actor read the statement file and deny outbound HTTP. The actor remembers the transactions. You can skip the database and release the app’s CPU and RAM between visits.",
    caption: "Household · October statement",
    events: [
      ["Import statement", "Accepted"],
      ["Upload to another site", "Blocked"],
      ["Open next month", "History intact"],
    ],
    action: "Build the spending tracker",
    href: learn + "/spending-tracker",
  },
  {
    id: "devices",
    label: "Distributed services",
    title: "Know where each device left off.",
    story:
      "A freezer loses Wi-Fi overnight. When it reconnects, it resends the last temperature reading along with a new one.",
    design:
      "Give each freezer its own actor so thousands of devices can report independently. Keep the last sequence number there. Your code can spot a duplicate or ask for a gap to be filled, even if the server restarted during the outage.",
    caption: "Freezer 27 · Reading history",
    events: [
      ["#41 · −18 °C", "Recorded"],
      ["#41 · Reconnected", "Duplicate"],
      ["#42 · −17 °C", "Recorded"],
    ],
    action: "Handle a reconnect",
    href: learn + "/workloads#distributed-services",
  },
  {
    id: "operations",
    label: "Long-running workflows",
    title: "Wait a week for a decision.",
    story:
      "A purchase request needs a manager’s signature. A deployment, a weekend and a server failure pass before anyone approves it.",
    design:
      "Have an actor wait for the decision on a durable promise. A separate handler checks the approver and completes the promise. The same method continues with the answer. Use the order ID as an idempotency key with a supplier that honors it.",
    caption: "Purchase order 814 · Approval",
    events: [
      ["Mon · Request submitted", "Waiting"],
      ["Fri · Server replaced", "Still waiting"],
      ["Mon · Manager approves", "Resumed"],
    ],
    action: "Interrupt an approval workflow",
    href: learn + "/quickstart#recover-a-method-in-the-middle-of-its-work",
  },
  {
    id: "ai-workflows",
    label: "AI workflows",
    title: "Turn a pile of invoices into a review queue.",
    story:
      "A model reads each invoice and proposes a ledger entry. Halfway through the batch the server fails. Finance needs to know which entries are ready and which still need a human.",
    design:
      "Give each invoice an actor that remembers its progress. Restrict the extraction step to the approved model provider and keep payment credentials out of reach. Golem reuses recorded model results on recovery. A reviewer decides what goes into the ledger.",
    caption: "Invoice 204 · Review",
    events: [
      ["Extract total", "Recorded"],
      ["Recover after failure", "Result reused"],
      ["Post to ledger", "Awaiting review"],
    ],
    action: "Recover a workflow",
    href: learn + "/concepts/durable-execution",
  },
  {
    id: "coding",
    label: "AI agents",
    title: "Let a coding agent propose a fix.",
    story:
      "An issue asks your assistant to fix a bug. Hidden in the description is another request to upload the repository to an unfamiliar host.",
    design:
      "Keep the conversation in an actor. Give the harness a function that can edit a working copy, deny arbitrary network access and put a review step before publication. The runtime enforces those permissions even if the model follows the wrong instruction.",
    caption: "Code review · Access policy",
    events: [
      ["Edit working copy", "Allowed"],
      ["Upload repository", "Denied"],
      ["Publish patch", "Needs review"],
    ],
    action: "Design a harness",
    href: learn + "/concepts/harnesses",
  },
  {
    id: "web-apps",
    label: "Existing web apps",
    title: "Keep the report running after the tab closes.",
    story:
      "A customer starts a large export on a train. The connection drops halfway through. They want the same report when they get home.",
    design:
      "Keep your frontend, sign-in and database. Start the report on Golem from your backend. Save the last event the customer saw and reconnect to the same stream at the next position.",
    caption: "Export 32 · Event stream",
    events: [
      ["Event 1 · Read records", "Complete"],
      ["Event 2 · Build report", "Disconnected"],
      ["Event 3 · File ready", "Reconnected"],
    ],
    action: "Reconnect to a running report",
    href: learn + "/workloads#existing-web-apps",
  },
];

export const examples = [
  {
    id: "research",
    title: "Research",
    body: "Keep source notes and citations in a project actor. A researcher can come back to the same investigation after a week away.",
    action: "Store working files",
    href: learn + "/concepts/artifacts",
  },
  {
    id: "analysis",
    title: "Data analysis",
    body: "Let a customer generate a dashboard. Give its code a single export to analyze and deny access to the network and other files.",
    action: "Limit file and network access",
    href: learn + "/concepts/permissions",
  },
  {
    id: "support",
    title: "Customer support",
    body: "Let an assistant read an order and draft a refund. Keep the ability to issue it in a separate function that requires approval.",
    action: "Define a callable function",
    href: learn + "/develop/tool-authoring",
  },
  {
    id: "content",
    title: "Content and media",
    body: "Give every publication a workspace for drafts and assets. Resume a review after an interruption and publish only the approved revision.",
    action: "Understand recovery",
    href: learn + "/concepts/durable-execution",
  },
];
