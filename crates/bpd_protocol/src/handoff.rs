//! what an attach hands the agent it loads into a running program
//!
//! a launched agent reads the session's endpoint and token out of its
//! environment, which bpd built. a program bpd attaches to was started by
//! somebody else, so its environment is not bpd's to write and the values
//! arrive in a file instead: one `0600` file in a `0700` directory of the
//! user's cache, named in the script PEP 768 runs, read once and deleted by the
//! agent before it connects. never a command line and never the environment,
//! for the reason [`crate::env`] takes them back out of it
//!
//! one value per line, in a fixed order. defined here, once, for the reason
//! the environment's names are: two copies of a format is one copy too many

/// everything the agent needs to open a session, and to give one to a child
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    /// the loopback endpoint the agent connects back to
    pub endpoint: String,
    /// this session's token, hex encoded
    pub token: String,
    /// the token an `exec`'d child presents — see [`crate::env::CHILD_TOKEN`]
    pub child_token: String,
    /// the directory holding the `sitecustomize` a child is entered through —
    /// see [`crate::env::SITECUSTOMIZE`]
    pub sitecustomize: String,
}

impl Handoff {
    /// the file's contents
    #[must_use]
    pub fn render(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n",
            self.endpoint, self.token, self.child_token, self.sitecustomize
        )
    }

    /// read the file's contents back, or say what is wrong with them
    ///
    /// # errors
    ///
    /// when the contents are not four lines, which is a handoff written by a
    /// different bpd than the agent's
    pub fn parse(contents: &str) -> Result<Self, String> {
        let lines: Vec<&str> = contents.lines().collect();
        let [endpoint, token, child_token, sitecustomize] = lines.as_slice() else {
            return Err(format!(
                "the handoff holds {} lines and this agent reads 4. the engine and \
                 the agent ship together and disagree about it, which means the \
                 agent loaded is not the one this bpd built",
                lines.len()
            ));
        };
        Ok(Self {
            endpoint: (*endpoint).to_owned(),
            token: (*token).to_owned(),
            child_token: (*child_token).to_owned(),
            sitecustomize: (*sitecustomize).to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handoff_reads_back_as_written() {
        let handoff = Handoff {
            endpoint: "127.0.0.1:5000".to_owned(),
            token: "ab".repeat(32),
            child_token: "cd".repeat(32),
            sitecustomize: "/home/someone/.cache/bpd/children/x".to_owned(),
        };
        assert_eq!(Handoff::parse(&handoff.render()), Ok(handoff));
    }

    #[test]
    fn a_handoff_of_another_shape_is_refused() {
        assert!(Handoff::parse("127.0.0.1:5000\n").is_err());
    }
}
