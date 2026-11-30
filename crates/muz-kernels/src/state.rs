use muz_rt::{SnapshotError, SnapshotReader, SnapshotWriter};
pub(crate) trait State {
    const SIZE: usize;
    fn bytes(&self) -> usize {
        Self::SIZE
    }
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError>;
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError>;
}
macro_rules! scalar {
    ($t:ty,$put:ident,$get:ident) => {
        impl State for $t {
            const SIZE: usize = size_of::<Self>();
            fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
                w.$put(*self)
            }
            fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
                *self = r.$get()?;
                Ok(())
            }
        }
    };
}
scalar!(f32, write_f32, read_f32);
scalar!(f64, write_f64, read_f64);
scalar!(u32, write_u32, read_u32);
scalar!(u64, write_u64, read_u64);
impl<T: State, const N: usize> State for [T; N] {
    const SIZE: usize = T::SIZE * N;
    fn bytes(&self) -> usize {
        if T::SIZE == 0 {
            self.iter().map(State::bytes).sum()
        } else {
            Self::SIZE
        }
    }
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        for elem in self {
            elem.encode(w)?;
        }
        Ok(())
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        for elem in self {
            elem.decode(r)?;
        }
        Ok(())
    }
}
macro_rules! state {
    ($vis:vis struct $name:ident { $($field:ident: $ty:ty),* $(,)? }) => {
        #[derive(Default, Clone, Copy)]
        $vis struct $name {
            $(pub(crate) $field: $ty),*
        }

        impl $crate::state::State for $name {
            const SIZE: usize = 0 $(+ <$ty as $crate::state::State>::SIZE)*;

            fn encode(&self, _writer: &mut muz_rt::SnapshotWriter<'_>) -> Result<(), muz_rt::SnapshotError> {
                $(self.$field.encode(_writer)?;)*
                Ok(())
            }

            fn decode(&mut self, _reader: &mut muz_rt::SnapshotReader<'_>) -> Result<(), muz_rt::SnapshotError> {
                $(self.$field.decode(_reader)?;)*
                Ok(())
            }
        }
    }
}
impl<T: State> State for Vec<T> {
    const SIZE: usize = 0;
    fn bytes(&self) -> usize {
        if T::SIZE != 0 {
            self.len() * T::SIZE
        } else {
            self.iter().map(State::bytes).sum()
        }
    }
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        for x in self {
            x.encode(w)?;
        }
        Ok(())
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        for x in self {
            x.decode(r)?;
        }
        Ok(())
    }
}
macro_rules! payload {
    ($name:ty, $($field:ident),+ ) => {
        impl crate::state::State for $name {
            const SIZE:usize=0;
            fn bytes(&self)->usize { 0 $( + self.$field.bytes() )+ }
            fn encode(&self,w:&mut muz_rt::SnapshotWriter<'_>)->Result<(),muz_rt::SnapshotError>{
                $(self.$field.encode(w)?;)+ Ok(())
            }
            fn decode(&mut self,r:&mut muz_rt::SnapshotReader<'_>)->Result<(),muz_rt::SnapshotError>{
                $(self.$field.decode(r)?;)+ Ok(())
            }
        }
    }
}

// Recomputed from parameters before use. Derived coefficients occupy no snapshot bytes.
#[derive(Default, Clone, Copy)]
pub(crate) struct Derived<T>(pub(crate) T);
impl<T: Default> State for Derived<T> {
    const SIZE: usize = 0;
    fn encode(&self, _: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn decode(&mut self, _: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.0 = T::default();
        Ok(())
    }
}
