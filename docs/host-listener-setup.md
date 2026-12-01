# Named Unix listeners with host identities

By default `unix-listen` creates a private user and network namespace. A named launch that needs
real host peer credentials can instead opt into `unix-listen-identity = "host"`. This mode still
creates a private network namespace and binds its own pathname socket. It uses the invoking UID,
GID and supplementary groups without changing them. The same Landlock, seccomp, `no_new_privs`,
execution ceiling and `run-binary` grant still apply. No daemon or protocol relay is involved.

## Host administrator setup

1. Build `cargo build --release -p saddle-sandbox --bin saddle-host-listener` from the same
   reviewed source as Saddle. Install the **helper only** as `/usr/libexec/saddle-host-listener`,
   owned by root and not writable by group or others. Grant only `cap_sys_admin=ep` to that file,
   never to `saddle` itself. Restrict read/execute access to the intended requester (for example with a
   per-UID ACL on the helper rather than membership in the approver group). Install from a trusted
   build, not an agent-writable artifact. The helper uses the capability solely for `CLONE_NEWNET`,
   drops all capabilities, sets `no_new_privs`, then passes control to the regular sandbox helper.
   Mounts that disable file capabilities, containers that mask `CAP_SYS_ADMIN`, and parents already
   under `no_new_privs` cannot use this mode.
2. Create one dedicated listener directory on a filesystem that supports setgid inheritance and
   POSIX ACLs. Make it root-owned, setgid, sticky, owned by the listener group, and inaccessible to
   others. Give the requester a named user ACL to create and clean up their socket; give the group
   search/read access. For example, for requester UID `1002` and listener group GID `941`:

   ```sh
   install -d -o root -g 941 -m 3750 /run/example-listener
   setfacl -m u:1002:rwx,g::r-x,m::rwx,o::--- /run/example-listener
   ```

   Those are example IDs and a new directory, not commands to run over an existing shared path.
   `/run` is normally volatile; arrange for the permissions to be recreated at boot. Saddle does
   not change ownership or ACLs on launch. Parent directories must be real, root-owned, and not
   writable by group or others. This grants no requester membership in the listener group. On
   Linux, a new socket inherits the setgid parent's group, and its owner can `chown` it to the
   same UID and GID without having group membership. The application still sets the socket's mode.
3. In root-owned `/etc/saddle/unix-listen-host` (readable by requesters, not writable by group or
   others), list `requester-uid directory-gid /absolute/directory`, one exact tuple per line.
   For example: `1002 941 /run/example-listener`. Use the requester's **UID**, not their primary
   GID. Paths containing whitespace aren't accepted in this file. Keep `/etc/saddle` root-owned
   and non-writable by group or others. Only listed tuples can start a host-identity listener
   through Saddle. The setup program is not a privileged filesystem or exec broker; even if run
   directly, its privileged operation can only create a new network namespace for itself.

## Launch profile

```toml
[launch-profiles.example]
executable = "/usr/local/bin/example-server"
unix-listen = ["/run/example-listener"]
unix-listen-identity = "host"
unix-listen-directory-group = 941
```

Only one listener directory is accepted in host mode. Remove `preserve-primary-gid`: there is no
user-namespace mapping in this mode. `net`, `ssh-hosts`, and `unix-sockets` still cannot be combined
with `unix-listen`. Overriding `unix-listen-identity` to `"namespaced"` restores the default and
clears the inherited directory GID. Grant `run-binary` for the profile as usual.

`unix-listen` still permits only socket creation. An application that needs to list or remove
entries needs separate `read` or `write` claims as appropriate. A program that uses local NSS for
peer UIDs and groups may need `/etc/passwd` and `/etc/group` in `read`; `no_new_privs` still prevents
an approved command from gaining privileges via setuid or file capabilities.

## Host integration check

Use a dedicated test directory prepared as above. From the requester account, outside an existing
Saddle exec sandbox, run the ignored fixture with `SADDLE_HOST_LISTENER_TEST_DIR`,
`SADDLE_HOST_LISTENER_TEST_GID`, and `SADDLE_HOST_LISTENER_TEST_PEER_UID` set:

```sh
cargo nextest run -p saddle-sandbox --run-ignored only \
  -E 'test(host_identity_listener_inherits_group_and_sees_the_real_peer)'
```

Once `host-listener-test.sock` exists in that directory, connect from the designated second account
(a member of the directory's group). For example, run this from that login:

```sh
python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); print(s.recv(128).decode(),end="")' \
  /run/example-listener/host-listener-test.sock
```

The test asserts that the requester's UID and primary GID are unchanged, the requester does not
belong to the socket group, the socket inherits the group and accepts a same-group `chown`, and
`SO_PEERCRED` returns the second login's actual UID. The client should print `host listener ok`.
