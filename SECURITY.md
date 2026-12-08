# Security policy

## Supported versions

Only the latest release receives security fixes. Seam updates itself, so please update before reporting.

## Reporting a vulnerability

Please do **not** open a public issue for a security problem.

Report it privately through GitHub: open the **Security** tab of this repository and choose
[**Report a vulnerability**](https://github.com/zrscom/Seam/security/advisories/new).

Include the Seam version, the operating systems involved, and the steps to reproduce. Do not include your join code,
password or configuration files.

You will get an answer as soon as possible. Please give us reasonable time to release a fix before you publish
details.

## Scope

Seam is designed for a local network that may contain untrusted devices. Of particular interest:

- joining a Space, or reading its traffic, without the join code and password;
- a member of a Space gaining more than membership allows, for example staying after removal;
- reading or writing files outside the transfer folder through clipboard or file transfer;
- installing an update that was not signed by the project.
