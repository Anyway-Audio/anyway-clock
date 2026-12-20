# Trademark policy

> **Draft, pending legal review.** Nothing here is legal advice; where this
> page and a signed agreement or the licence differ, those govern.

The code of Anyway Clock is free software under its licence (see
[LICENSE](LICENSE)). That licence covers copyright; it gives no right to the
project's names, as section 7(e) of the AGPL allows. This page says how the
names may be used. Its aim is simple: a name of this project on a product
should mean something true, and "compatible" should mean a product people
can control openly.

## The names

These names and marks, and names or marks confusingly like them, are used
by Chase Fiore: the brand **Anyway Audio**, its "anyway." wordmark and its
logo (the Corner mark), and the names of projects that fit together under that
brand:

- **Anyway Stream**: AES67 audio over IP
  (https://github.com/Anyway-Audio/anyway-stream);
- **Anyway Control**: AES70 device control
  (https://github.com/Anyway-Audio/anyway-control);
- **Anyway Route**: patching, built on both
  (https://github.com/Anyway-Audio/anyway-route);
- **Anyway Clock**: a PTP grandmaster's set-up, health and control (this
  project).

The brand, the wordmark and the logo are covered by this policy in the
same way as the project names: wherever this page says how a project's
name may be used, the same applies to them.

None is a registered trademark at the time of writing, and none has yet
been cleared against existing marks.

## What anyone may do

Without asking:

- **Refer to the projects truthfully:** "built with Anyway Stream", "uses the
  Anyway Control crates", "tested against Anyway Clock 0.1", in documentation,
  articles, talks, product descriptions and comparisons.
- **Pass on unchanged copies** (source or packages, as published) under
  the project's own names: an unchanged copy of Anyway Clock may be called
  Anyway Clock.
- **Name a changed version or fork** by a name of its own, and say what it
  is: "based on Anyway Clock". A changed version that is published or shipped
  does not use a project name as its own name, so that nobody mistakes it
  for the original.
- **Name an add-on after what it works with,** with your own name first:
  `acme-anyway-bridge`, or "Acme bridge for Anyway Clock", as long as its
  description says it is not part of the project. A name that starts with
  a project's name (`anyway-…`, "Anyway Bridge") looks like part of the
  project, and needs permission.

## The "Anyway compatible" label, and the other names alike

"Anyway compatible", "Anyway Stream compatible", "Anyway Control
compatible", "Anyway Route compatible" and "Anyway Clock compatible"
(and the same as a badge, label or heading) are reserved for products that
keep the network open. A product may carry such a label only while:

1. **It works with the project over the open standard** that the project
   implements (AES67 for Anyway Stream; AES70 over OCP.1 for Anyway
   Control; AES67 and AES70 for Anyway Route; IEEE 1588 PTP for Anyway
   Clock), and has been tried with a released version.
2. **It is controllable by any AES70 controller, without locks:** no
   approved-controller list, key, account or paid unlock stands between a
   controller and the functions the label is about. Access control that
   the product's owner sets (passwords, AES70 secure sessions) is fine.
3. **It does not imply endorsement:** the label is the maker's claim; it
   does not say or suggest that the project or Chase Fiore makes,
   certifies or endorses the product, unless a written agreement says so.

These conditions apply to the label. They do not limit what the licence
lets anyone do with the code, nor a plain, true statement of fact such as
"works with Anyway Clock 0.1" (see "What anyone may do"). A commercial licence
([COMMERCIAL.md](COMMERCIAL.md)) does not by itself give the right to the
label; the same conditions apply.

## Everything else

Any other use (a name in a product's or company's own name, a name in a
domain name, merchandise) needs permission first: ask as
[COMMERCIAL.md](COMMERCIAL.md) describes, by email or through GitHub. Report a use that
seems to break this policy the same way.
