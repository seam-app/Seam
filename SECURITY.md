# Security policy

## Supported versions

Only the latest release receives security fixes. Seam updates itself, so please update before reporting.

## Reporting a vulnerability

Please do **not** open a public issue for a security problem.

Report it privately through GitHub: open the **Security** tab of this repository and choose
[**Report a vulnerability**](https://github.com/seam-app/Seam/security/advisories/new).

Include the Seam version, the operating systems involved, and the steps to reproduce. Do not include your join code,
password or configuration files.

You will get an answer as soon as possible. Please give us reasonable time to release a fix before you publish
details.

## Trust model

Every computer in a Space is fully trusted by the others: it can take over the keyboard and mouse, read the clipboard
and send files. This is how Seam works, not a vulnerability. Add only computers you control, set a password for the
Space on a network you share with other people, and keep "Allow new computers" off when you are not adding one (it
turns itself off after a computer joins, or after 10 minutes).

Seam is made for a local network. It listens on every network interface of the computer (TCP and UDP 24800 and the
next port), so that it also works over a VPN or a second adapter. It opens no ports on your router and uses no relay.
If you forward these ports, or the computer has a public address that no firewall filters (common with IPv6), Seam can
be reached from the internet; the join code and password are then the only protection of an open space.

After updating from 0.8.4 or older, create a new join code (Settings, Join code): older versions announced the code on
the local network in a way that did not protect it well enough.

## Scope

Seam is designed for a local network that may contain untrusted devices. Of particular interest:

- joining a Space, or reading its traffic, without the join code and password;
- a member of a Space gaining more than membership allows, for example staying after removal;
- reading or writing files outside the transfer folder through clipboard or file transfer;
- installing an update that was not signed by the project.
