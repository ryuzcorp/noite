### Changed

- The Caddy build stage follows Docker's re-push of `caddy:2.11.9-builder` (`sha256:debf8261e1329521375b2b780e854f0fd0f34d47d866df1cd31647f21b139257`). The linux/amd64 and linux/arm64 manifests Noite builds from are byte-identical; only the Windows legs moved. Caddy is still 2.11.9.
