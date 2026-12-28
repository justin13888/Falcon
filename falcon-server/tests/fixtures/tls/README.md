Throwaway certificates for `tests/cli.rs`, valid until 2126. `ca.pem` signed
both `server.pem` (`localhost`, `127.0.0.1`) and `client.pem`; its key was
discarded. Nothing outside the tests trusts them.
