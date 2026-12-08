# Imagen de lcr para `ubuntu-latest` y `ubuntu-24.04` (ADR 0002, opción B): la de `act` más lo que
# el runner de GitHub trae de serie y a ella le falta, medido con la prueba de compatibilidad.
FROM catthehacker/ubuntu:act-24.04

# Rust como en el runner de GitHub: rustup con la estable, rustfmt y clippy en el HOME del usuario.
ENV CARGO_HOME=/root/.cargo \
    RUSTUP_HOME=/root/.rustup \
    PATH=/root/.cargo/bin:$PATH

# Las librerías compartidas que necesita el Chromium de Playwright o Puppeteer (las de
# `playwright install-deps chromium` en Ubuntu 24.04) y las fuentes para que las páginas se pinten.
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      libasound2t64 libatk-bridge2.0-0t64 libatk1.0-0t64 libatspi2.0-0t64 libcairo2 \
      libcups2t64 libdbus-1-3 libdrm2 libgbm1 libglib2.0-0t64 libnspr4 libnss3 \
      libpango-1.0-0 libx11-6 libxcb1 libxcomposite1 libxdamage1 libxext6 libxfixes3 \
      libxkbcommon0 libxrandr2 xvfb fonts-liberation fonts-noto-color-emoji \
 && rm -rf /var/lib/apt/lists/*

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable \
          --component rustfmt,clippy \
 && rustc --version && cargo --version && cargo clippy --version
