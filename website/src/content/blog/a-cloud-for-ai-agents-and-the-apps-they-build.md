---
title: "A Cloud for AI Agents and the Apps They Build"
date: "2026-12-23T12:00:00Z"
author: "John A. De Goes"
tags: ["Announcements", "Product Updates"]
slug: "a-cloud-for-ai-agents-and-the-apps-they-build"
description: "Why Golem agents and tools are now actors and functions, and what it takes to run the apps your coding agent builds. Try the new Golem website."
draft: false
---

In October, when I [announced Golem 1.6](/blog/golem-1-6-agents-tools-and-artifacts/), the first agent I showed you was called `CounterAgent`.

Its one method, `increment`, added one to a number.

Now, in my defense, computer scientists have been talking about _agents_ for decades. But if I told you today that I’d built an agent, you might reasonably ask me which model I used.

Somehow I doubt you’d be satisfied with my answer.

_The actor model._

So I think it’s time we gave the word _agent_ back to the AI folks!

I’m delighted to announce that we’ve launched the [new Golem website](https://golem.cloud/), where we call our agents **actors** and our tools **functions**.

The same cloud that runs your coding agent can run the apps it writes. In our [interactive simulation](https://golem.cloud/#demo), try to get a spending tracker to send a sample bank statement to a site you’ve forbidden it to contact.

## Agents, Actors, and Artifacts

These days, when we talk about an AI agent, we generally mean an instance of a harness that runs a model in a loop and gives it access to tools.

In Golem, an **actor** is a stateful object with an identity and methods. Each actor gets its own durable WebAssembly virtual machine, complete with private memory and a filesystem.

A **function** is stateless. Each invocation gets a fresh sandbox.

So now I can tell you that an AI agent can run in a Golem actor and use a Golem function as a tool, and you’ll know what I’m talking about.

We’re in good company. [Rivet](https://rivet.dev/docs/actors/agents/durability/) uses _actor_, and [Restate recently previewed Durable Actors](https://restate.dev/blog/durable-actors).

Golem 1.6.5 introduced [aliases in the CLI and SDKs](https://learn.golem.cloud/v1.6/terminology), so your existing code continues to work. In the TypeScript SDK (2.0.5), `defineActor` and `defineAgent` are the same function.

## Can I Get a Link?

My October post was entitled _Golem 1.6: Agents, Tools, and Artifacts_. I think I gave the most interesting of the three the least interesting name.

We called the interactive web applications that agents build _artifacts_.

In [The Rise of the Agent Runtime](/blog/the-rise-of-the-agent-runtime/), I wrote about a salesperson who asks for a summary of her customer’s activity over the past 90 days. Behind the scenes, a coding agent writes a little program to generate the summary.

Suppose she likes the result so much that she asks a follow-up question.

> Can I get a link so anyone on my team can do this for any of their customers?

From the perspective of the coding agent, the little web application it builds and deploys for her is an _artifact_.

From the perspective of the sales team, it’s the whole point of the exercise!

In May 2025, we [decided to focus on agentic applications](/blog/golem-prepares-for-major-refocus-on-agentic-applications/). By 1.6, we’d built a coding agent whose harness and tools ran entirely inside Golem, right down to `npm` and the TypeScript compiler.

What I find tremendously exciting is how much of the machinery we built to run that agent is _exactly_ what you want to run the applications it writes.

Take security. I’d like my sales team to have access to customer data. I’d be considerably less enthusiastic about sending that data to some random server on the Internet.

I may have absolutely no idea what’s in the hundredth revision of that application. Yet I know perfectly well which services I’m willing to let it talk to. I can allow connections to just those services. Golem enforces that policy outside the application, where its code can’t change it.

## The Economics of Adding One

Getting back to our humble counter, how much code does it take to increment a number?

Now suppose you’d like that number to survive the loss of the machine on which you incremented it. How much code? How much infrastructure? Who’s going to operate it?

In Golem, the code is still `this.count += 1`.

Once memory outlives the machine, a remarkable amount of cloud infrastructure turns back into ordinary application code. A map can stay a map. If you need SQL, you can run SQLite on the actor’s own filesystem. If a hundred requests to increment the same counter arrive at once, Golem queues them up.

Even the local variables of a method can outlive the machine. An actor can wait three weeks for somebody to approve a request and continue on the very next line of code.

I’d much rather have my coding agent implement the approval rules. We’ve already figured out how to wait three weeks!

Now for my favorite part. If your application can survive the loss of a machine, why on earth would you hang onto the machine for three weeks?

Golem gives it back. When the last function finishes and all the actors are suspended, your whole application can scale to zero compute, right in the middle of a job.

## A Cloud for Every App, Whoever Wrote It

Suppose our salesperson sends the link to her whole team and nobody else ever clicks on it.

Is it worth keeping the app around just for her?

If I have to provision a database, operate a server and pay for both twenty-four hours a day so she can use the app for five minutes a week, I’m going to think twice.

If her coding agent can deploy the whole thing to Golem and the app can sleep the rest of the week, she can have a dozen of them!

For most of the history of commercial software, enough other people had to share your problem to make it worth solving.

I think some of the best software you’ll ever use will have exactly one user.

That’s the future we’re building Golem for, and I’d love for you to [take the new website for a spin](https://golem.cloud/#demo).

Our simulated spending tracker has gone to sleep halfway through a report. The exchange rate has changed. Which rate will it use when you wake it up?

Oh, and if you’re wondering whatever became of `CounterAgent`, [it’s in the quickstart](https://learn.golem.cloud/v1.6/quickstart). We shut down the server just as it gets to three.
