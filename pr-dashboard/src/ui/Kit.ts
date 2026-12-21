import type { View } from "effect/ui"
import type { Html } from "effect/ui/html"
import { Button, Collapsible, Field, Input, Select, ToggleGroup } from "effect/ui/kit"

// The Effect UI Kit components the pages use, each drawn and styled once here. The kit owns the
// keyboard, focus and ARIA; these wrappers own the markup and the classes in `styles.ts`. Typing
// `h` as `Html.H<M>` lets any component's view call them with its own message type.

export interface Choice {
  readonly value: string
  readonly label: string
  readonly count?: number | undefined
  readonly title?: string | undefined
}

// A row of buttons where exactly one is pressed. Pressing the pressed one again keeps it.
export const ChoiceGroup = <M>(h: Html.H<M>, options: {
  readonly key: string
  readonly label: string
  readonly value: string
  readonly choices: ReadonlyArray<Choice>
  readonly onPick: (value: string) => M
  readonly className?: string
}) =>
  ToggleGroup(h, {
    key: options.key,
    props: { value: [options.value], items: options.choices.map((c) => ({ value: c.value })) },
    onEmit: ({ value }) => (value[0] === undefined ? undefined : options.onPick(value[0])),
    view: (group) =>
      group.root(
        h.div.class("filters", options.className ?? "").attr("aria-label", options.label)
      ).children(
        options.choices.map((c) =>
          group.item({ element: h.button.attr("title", c.title), value: c.value }).children(
            c.label,
            c.count === undefined ? null : h.span.class("num").children(String(c.count))
          )
        )
      )
  })

// A labelled select. The caller keeps which select is open, so only one opens at a time.
export const Picker = <M>(h: Html.H<M>, options: {
  readonly key: string
  readonly label: string
  readonly value: string
  readonly choices: ReadonlyArray<Choice>
  readonly open: boolean
  readonly onOpen: (open: boolean) => M
  readonly onPick: (value: string) => M
}) =>
  Select(h, {
    key: options.key,
    props: {
      open: options.open,
      value: options.value,
      // The list drops below the trigger, so it never hides the filter's own label.
      alignItemWithTrigger: false,
      items: options.choices.map((c) => ({ value: c.value, label: c.label }))
    },
    onEmit: {
      RequestedOpen: () => options.onOpen(true),
      RequestedClose: () => options.onOpen(false),
      Picked: ({ value }) => (typeof value === "string" ? options.onPick(value) : undefined),
      Settled: () => undefined
    },
    view: (select) =>
      h.div.class("picker").children(
        select.label(h.div.class("picker-label")).children(options.label),
        select.trigger(h.button.class("picker-trigger", options.value !== "" && "on")).children(
          select.value(h.span),
          select.icon(h.span.class("picker-icon")).children("▾")
        ),
        select.positioner(h.div.class("picker-positioner")).children(
          select.popup(h.div.class("picker-popup")).children(
            options.choices.map((c) =>
              select.item({ element: h.div.class("picker-item"), value: c.value }).children(
                select.itemIndicator({ element: h.span.class("picker-check"), value: c.value })
                  ?.children("✓") ?? h.span.class("picker-check"),
                select.itemText(h.div.class("picker-text")).children(c.label)
              )
            )
          )
        )
      )
  })

// A labelled text input with an optional hint and error, as a kit Field.
export const TextField = <M>(h: Html.H<M>, options: {
  readonly key: string
  readonly label: string
  readonly value: string
  readonly hint?: string | undefined
  readonly placeholder?: string | undefined
  readonly error?: string | null | undefined
  readonly type?: string | undefined
  readonly onUpdate: (value: string) => M
}) =>
  Field(h, {
    key: options.key,
    props: { invalid: (options.error ?? null) !== null, described: options.hint !== undefined },
    view: (field) =>
      field.root(h.div.class("text-field")).children(
        field.label(h.label.class("text-field-label")).children(options.label),
        Input(h, {
          element: field.control(
            h.input.class("text-field-input").attrs({
              type: options.type ?? "text",
              placeholder: options.placeholder
            })
          ),
          props: { value: options.value },
          onUpdate: ({ value }) => options.onUpdate(value)
        }),
        options.hint === undefined
          ? null
          : field.description(h.p.class("text-field-hint"))?.children(options.hint),
        field.error(h.p.class("text-field-error"))?.children(options.error ?? "")
      )
  })

type Kids<M> = ReadonlyArray<View.Children<M, never>[number]>

// A section whose heading button shows and hides its content.
export const Fold = <M>(h: Html.H<M>, options: {
  readonly key: string
  readonly open: boolean
  readonly title: Kids<M>
  readonly onToggle: (open: boolean) => M
  readonly body: () => Kids<M>
}) =>
  Collapsible(h, {
    key: options.key,
    props: { open: options.open },
    onEmit: {
      Toggled: ({ open }) => options.onToggle(open),
      Settled: () => undefined
    },
    view: (c) =>
      c.root(h.div.class("fold")).children(
        c.trigger(h.button.class("fold-trigger")).children(
          h.span.class("fold-icon").children(options.open ? "▾" : "▸"),
          ...options.title
        ),
        c.panel(h.div.class("fold-panel"))?.children(...options.body())
      )
  })

// A plain action button from the kit, with a style: "primary", "quiet" or "danger".
export const Action = <M>(
  h: Html.H<M>,
  options: { readonly onPress: M; readonly tone?: string; readonly disabled?: boolean }
) =>
  Button(h, {
    element: h.button.class("action", options.tone ?? "quiet"),
    props: { disabled: options.disabled ?? false, type: "button" },
    onPress: options.onPress
  })
