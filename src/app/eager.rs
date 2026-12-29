use leptos::prelude::{AnyView, IntoAny, RenderHtml};

pub(super) trait IntoEagerAny: RenderHtml {
    /// Erases an eager view without generating a separate async hydration tree.
    ///
    /// The app hydrates synchronously via `hydrate_body`. Use this only for views
    /// that can hydrate without waiting; lazy routes and their async descendants
    /// need ordinary `into_any` so they can wait for their code to load.
    fn into_eager_any(self) -> AnyView {
        #[cfg(all(feature = "hydrate", not(feature = "ssr")))]
        let self_view = client::Eager(self);
        #[cfg(not(all(feature = "hydrate", not(feature = "ssr"))))]
        let self_view = self;

        self_view.into_any()
    }
}

impl<T: RenderHtml> IntoEagerAny for T {}

#[cfg(all(feature = "hydrate", not(feature = "ssr")))]
mod client {
    use leptos::tachys::{
        html::attribute::{Attribute, any_attribute::AnyAttribute},
        hydration::Cursor,
        ssr::StreamBuilder,
        view::{Position, PositionState, Render, RenderHtml, add_attr::AddAnyAttr},
    };

    pub(super) struct Eager<T>(pub(super) T);

    impl<T: Render> Render for Eager<T> {
        type State = T::State;

        fn build(self) -> Self::State {
            self.0.build()
        }

        fn rebuild(self, state: &mut Self::State) {
            self.0.rebuild(state);
        }
    }

    impl<T: AddAnyAttr> AddAnyAttr for Eager<T> {
        type Output<A: Attribute> = Eager<T::Output<A>>;

        fn add_any_attr<A: Attribute>(self, attr: A) -> Self::Output<A> {
            Eager(self.0.add_any_attr(attr))
        }
    }

    impl<T: RenderHtml> RenderHtml for Eager<T> {
        type AsyncOutput = T::AsyncOutput;
        type Owned = Eager<T::Owned>;

        const MIN_LENGTH: usize = T::MIN_LENGTH;
        const EXISTS: bool = T::EXISTS;

        fn dry_resolve(&mut self) {
            self.0.dry_resolve();
        }

        async fn resolve(self) -> Self::AsyncOutput {
            self.0.resolve().await
        }

        fn html_len(&self) -> usize {
            self.0.html_len()
        }

        fn to_html_with_buf(
            self,
            buf: &mut String,
            position: &mut Position,
            escape: bool,
            mark_branches: bool,
            extra_attrs: Vec<AnyAttribute>,
        ) {
            self.0
                .to_html_with_buf(buf, position, escape, mark_branches, extra_attrs);
        }

        fn to_html_async_with_buf<const OUT_OF_ORDER: bool>(
            self,
            buf: &mut StreamBuilder,
            position: &mut Position,
            escape: bool,
            mark_branches: bool,
            extra_attrs: Vec<AnyAttribute>,
        ) {
            self.0.to_html_async_with_buf::<OUT_OF_ORDER>(
                buf,
                position,
                escape,
                mark_branches,
                extra_attrs,
            );
        }

        // AnyView stores both hydration functions for Owned. The default
        // hydrate_async calls this same synchronous implementation on poll.
        #[inline(never)]
        fn hydrate<const FROM_SERVER: bool>(
            self,
            cursor: &Cursor,
            position: &PositionState,
        ) -> Self::State {
            self.0.hydrate::<FROM_SERVER>(cursor, position)
        }

        fn into_owned(self) -> Self::Owned {
            Eager(self.0.into_owned())
        }
    }
}
