# App hosting UI

These screenshots show the frontend in mock mode. App data, generated addresses,
deployments and database responses are fixtures, not live hosted applications.
See [App hosting](README.md#app-hosting) for access boundaries and fixture switches.

## Request access

Open **Applications → Applet** in an organization that lacks `read:apps`.
Select **Get early access** to send the BoxLite team your organization, account
email and the name of the experimental feature. A successful submission shows a
confirmation on the same page. An App detail link opens this same request page.
Members with effective App read permission go directly to their Apps or to the
linked App and environment.

![App hosting early access request](review-assets/app-hosting/early-access.png)

## First app

An empty Applet list reuses the early-access illustration at a smaller size, with
an app-hosting definition and a single **New app** action. The shared coding-agent
logos accompany “Works well with your coding agent”, matching the early-access page. Creating an app leads
to the coding-agent setup instructions. Search and the toolbar action appear once
an app exists; members unable to create see the permission or suspension reason.
Recently deleted apps remain available below the empty state.

Preview this state in mock mode at
`/dashboard/apps?appHosting=enabled&appsPreview=empty`. Reloading resets this fixture;
creating an app within the preview switches to the populated list.

The **Scheduled deletion** column shows when the restoration window ends, not
when resource cleanup is guaranteed to finish. The deletion confirmation explains
this deadline; the restore notification confirms the app has returned to the list
without claiming that a deployed URL has already passed a health check.

## Application cards

The mock Apps list shows responsive application cards. Undeployed apps use an
unassembled outline Box; deployed apps without screenshots use the cloud-app
illustration. Illustrations leave a generous margin. Actual screenshots fill the
preview region. Card links open details; open-app and menu actions are independent.

![Application cards](review-assets/app-hosting/app-cards.png)

## Create an app

The creation dialog explains the next step: getting setup instructions for your
coding agent. CLI commands belong in the app overview’s handoff instructions.
After creating an app, copy the instructions from its overview into your coding
agent. The prompt includes the [Applet agent guide](https://boxlite.ai/agent.applet.md)
and selects the App and environment for `boxlite app deploy`.
The first healthy deployment publishes a stable preview URL with a generated hostname.

![Create application dialog](review-assets/app-hosting/create-app.png)

## Application details

Shared Console buttons, environment selector, typography and section headings
keep the application views consistent. Placeholder artwork remains visible until
an available screenshot loads.

![Application overview](review-assets/app-hosting/overview.png)

Primary and secondary tabs identify their active content without repeating the
label in a section heading below. Screen actions remain in a right-aligned toolbar;
embedded content groups such as Services and Schedules retain their headings.
Primary tabs and segmented secondary navigation use compact spacing. Secondary
screens support keyboard navigation and only mount the selected content.

![SQL console and compact navigation](review-assets/app-hosting/sql-console.png)

## Verification

The shared-control update passed all 1,664 Dashboard tests. Subsequent decorative
and spacing changes passed the production Dashboard build. Browser checks covered
card navigation, independent menus, secondary-tab keyboard navigation, dark/light
themes, narrow layouts and reduced-motion behavior. The screenshots do not verify
real deployment, payment, DNS, access approval or database execution.

## Capability empty states

Database setup, empty tables, file storage, sign-in, publishing and settings use
the same state title, short purpose description and visible, copyable agent request.
The title and description form one group above the prompt. **Copy prompt** and
**Paste into your agent** keep the handoff instruction next to the copy action.
Requests describe user actions and results without assuming a business scenario
or prescribing database engines, mount paths, login providers or CLI commands.
Missing search results and read errors remain distinct from setup guidance.

The Overview handoff presents API key setup before the copyable agent instructions.
Its key link leads to the existing API Keys page; users grant Apps read and write
permissions there. Mock handoff instructions use the API key login path.
