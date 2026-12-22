# puts a rust project's crates into the image, so the model can build and test it without network. the project is the
# build context:
#   docker build -t loupe-myproject -f rust.Dockerfile ../myproject
# this only downloads. nothing of the project is built, and its source does not stay in the image.
ARG BASE=loupe-rust
FROM $BASE AS crates
COPY . /src
RUN cd /src && CARGO_NET_OFFLINE=false cargo fetch --locked && chmod -R a+rwX /tmp/.cargo

FROM $BASE
# this is ~/.cargo for the model. docker fills the volume behind /tmp with what the image has there.
COPY --from=crates /tmp/.cargo /tmp/.cargo
