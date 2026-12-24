//! Managed image layers. Recipes are embedded Dockerfiles built from
//! public base images in isolated build containers (no project context).
//! Layer order is preserved; each layer extends the previous image.

use crate::EnvError;

pub const LAYERS: &[&str] = &["rust", "python", "node"];

pub fn validate_layers(layers: &[String]) -> Result<(), EnvError> {
    let mut seen: Vec<&String> = Vec::new();
    for l in layers {
        if !LAYERS.contains(&l.as_str()) {
            return Err(EnvError::Usage(format!(
                "unknown layer {l:?}; allowed: rust, python, node"
            )));
        }
        if seen.contains(&l) {
            return Err(EnvError::Usage(format!("duplicate layer {l}")));
        }
        seen.push(l);
    }
    Ok(())
}

/// Base image: non-root `agent`, read-only-friendly, `tini` reaping init,
/// a real shell and the worker binary at a fixed path.
pub fn base_dockerfile(worker_sha256: &str) -> String {
    format!(
        "FROM debian:bookworm-slim\n\
         LABEL llxprt.worker_build=\"{worker_sha256}\"\n\
         RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git tini && rm -rf /var/lib/apt/lists/*\n\
         RUN useradd -m -u 10001 -s /bin/sh agent && mkdir -p /workspace /deps /build /home/agent && chown -R agent:agent /workspace /deps /build /home/agent\n\
         COPY llxprt-code-rs-tools /usr/local/bin/llxprt-code-rs-tools\n\
         RUN status=0; /usr/local/bin/llxprt-code-rs-tools >/dev/null 2>&1 || status=$?; test $status -eq 2 || {{ echo 'worker binary does not run in this image' >&2; exit 1; }}\n\
         USER agent\n\
         WORKDIR /workspace\n\
         ENTRYPOINT [\"/usr/bin/tini\", \"--\"]\n\
         CMD [\"sleep\", \"infinity\"]\n"
    )
}

pub fn layer_dockerfile(name: &str, from: &str) -> Result<String, EnvError> {
    Ok(match name {
        "rust" => format!(
            "FROM {from}\n\
             USER root\n\
             ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH\n\
             RUN apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev && rm -rf /var/lib/apt/lists/*\n\
             RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o /tmp/rustup.sh && sh /tmp/rustup.sh -y --default-toolchain stable --profile minimal --no-modify-path && rm /tmp/rustup.sh\n\
             USER agent\n"
        ),
        "python" => format!(
            "FROM {from}\n\
             USER root\n\
             RUN apt-get update && apt-get install -y --no-install-recommends python3 python3-pip python3-venv && rm -rf /var/lib/apt/lists/*\n\
             USER agent\n"
        ),
        "node" => format!(
            "FROM {from}\n\
             USER root\n\
             RUN curl -fsSL https://deb.nodesource.com/setup_22.x -o /tmp/node.sh && bash /tmp/node.sh && apt-get install -y --no-install-recommends nodejs && rm -rf /tmp/node.sh /var/lib/apt/lists/*\n\
             USER agent\n"
        ),
        other => return Err(EnvError::Usage(format!("unknown layer {other}"))),
    })
}

/// Managed tag for a built image: the layer set (`base`, `rust-python`)
/// and the image ID, so a tag never moves to another image. Moving the
/// last tag off an image can delete it (Docker's containerd store) while
/// environments still use it.
pub fn image_tag(layers: &[String], image_id: &str) -> String {
    let set = if layers.is_empty() {
        "base".to_string()
    } else {
        layers.join("-")
    };
    format!(
        "llxprt-env:{set}-{}",
        image_id.trim_start_matches("sha256:")
    )
}
