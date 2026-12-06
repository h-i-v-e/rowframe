#[cfg(feature = "serde")]
pub struct SerializeBytes<'a>(pub &'a [u8]);

#[cfg(feature = "serde")]
impl serde::Serialize for SerializeBytes<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.0)
    }
}

// The facade's feature controls the impl, even when invoked from another crate.
#[cfg(feature = "serde")]
#[doc(hidden)]
#[macro_export]
macro_rules! __rowframe_query_serialize {
    ($name:ident $(<$row:lifetime>)?, $type_name:literal, $field_count:literal,
        $receiver:ident { $($column:literal => $value:expr),* $(,)? }) => {
        impl $(<$row>)? $crate::__private::serde::Serialize for $name $(<$row>)? {
            fn serialize<S: $crate::__private::serde::Serializer>(
                &$receiver,
                serializer: S,
            ) -> ::core::result::Result<S::Ok, S::Error> {
                use $crate::__private::serde::ser::SerializeStruct;

                let mut record = serializer.serialize_struct($type_name, $field_count)?;
                $(record.serialize_field($column, $value)?;)*
                record.end()
            }
        }
    };
}

#[cfg(not(feature = "serde"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __rowframe_query_serialize {
    ($($tokens:tt)*) => {};
}
