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

## Application cards

The mock Apps list shows responsive application cards. Undeployed apps use an
unassembled outline Box; deployed apps without screenshots use the cloud-app
illustration. Illustrations leave a generous margin. Actual screenshots fill the
preview region. Card links open details; open-app and menu actions are independent.

![Application cards](review-assets/app-hosting/app-cards.png)

## Create an app

After creating an app, copy the instructions from its overview into your coding
agent. The instructions select the App and environment for `boxlite app deploy`.
The first healthy deployment publishes a stable preview URL with a generated hostname.

![Create application dialog](review-assets/app-hosting/create-app.png)

## Application details

Shared Console buttons, environment selector, typography and section headings
keep the application views consistent. Placeholder artwork remains visible until
an available screenshot loads.

![Application overview](review-assets/app-hosting/overview.png)

Primary tabs and segmented secondary navigation use compact spacing. Secondary
screens support keyboard navigation and only mount the selected content.

![SQL console and compact navigation](review-assets/app-hosting/sql-console.png)

## Verification

The shared-control update passed all 1,664 Dashboard tests. Subsequent decorative
and spacing changes passed the production Dashboard build. Browser checks covered
card navigation, independent menus, secondary-tab keyboard navigation, dark/light
themes, narrow layouts and reduced-motion behavior. The screenshots do not verify
real deployment, payment, DNS, access approval or database execution.
