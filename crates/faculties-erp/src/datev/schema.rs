//! Stable identities and encodings for DATEV-Format exports, their booking
//! rows and their Debitoren/Kreditoren rows.
//!
//! Text is a long-text blob handle: a Buchungstext holds up to 60 characters
//! and a Belegfeld up to 36, and a fixed 32-byte string would cut them.
//! Calendar dates are civil days, never instants. Anchors minted with
//! `trible genid` on 2026-12-09 unless they were already present unused.

use triblespace::core::id::{id_hex, Id};
use triblespace::core::inline::encodings::money::Euro;
use triblespace::macros::attributes;
use triblespace::prelude::*;

use crate::finance::civil_day::CivilDay;

/// One booking row content as it occurs in one export file.
pub const KIND_BOOKING: Id = id_hex!("C25D0D1ACF8D046C93AE57EE1409B011");

/// An account number in one adviser's client chart (Berater, Mandant, Konto).
pub const KIND_ACCOUNT: Id = id_hex!("70D5CA6045A73076E616A7A4C483A6A6");

/// One DATEV-Format export file, identified by its exact bytes.
pub const KIND_BATCH: Id = id_hex!("14B5E9140513987F81E08DEB202C7049");

/// One Debitoren/Kreditoren row content as it occurs in one export file.
/// What the export says about a business partner account, not who they are.
pub const KIND_PARTY_RECORD: Id = id_hex!("374C116A496251B744A0748CF70612DD");

type Text = inlineencodings::Handle<blobencodings::UTF8String>;

pub mod booking {
    use super::*;

    attributes! {
        /// Signed amount derived from the magnitude and Soll/Haben indicator.
        /// Present only when the row's WKZ is EUR, so a euro total cannot take
        /// in a foreign amount by accident.
        "0AA1DE7B251B3BB906DD5C09B635F082" as pub amount: inlineencodings::Currency<Euro>;
        /// WKZ Umsatz as recorded (or the header's WKZ when the row leaves it
        /// blank), on every booking.
        "222076096830EFC69402E58EC58B4F9B" as pub currency: Text;
        /// Signed Umsatz in `currency`, exactly as recorded, when that is not EUR.
        /// Nothing is converted.
        "42192EC8409EC81B479871BB5D07AC9D" as pub recorded_amount: inlineencodings::R256BE;
        /// Kurs as recorded, when the row states one. Not applied by the importer.
        "75A7D086AE365382D1D913A5227A2BD5" as pub rate: inlineencodings::R256BE;
        /// Basis-Umsatz as recorded, signed by the row's Soll/Haben indicator,
        /// in `base_currency`.
        "2CF9F21C1507E3DBB0A6D709954B67CC" as pub base_amount: inlineencodings::R256BE;
        /// WKZ Basis-Umsatz as recorded.
        "F0E9A21B193B16DAA6D827EB1F220F7B" as pub base_currency: Text;
        /// Account to which the booking is posted.
        "E242F2A33C1405D69EED6E91CC63E4EA" as pub account: inlineencodings::GenId;
        /// Counter-entry account.
        "631499706921571582F02B8B2688C72B" as pub contra_account: inlineencodings::GenId;
        /// Document date: Belegdatum (TTMM) with the year from the header's WJ-Beginn.
        "807A0DBCC9842A1D894F7CADD79AE959" as pub posted_on: CivilDay;
        /// Verbatim Belegfeld 1 (document reference, up to 36 characters).
        "0B7BC33FC5D76BA326A03D4DCFCB5291" as pub document_number: Text;
        /// Verbatim Belegfeld 2.
        "282CE49253C4AE948C99F9A625A333DE" as pub document_field_2: Text;
        /// Verbatim Buchungstext (up to 60 characters).
        "F3455E5F50BBFABFA6160378F61C8E38" as pub text: Text;
        /// Verbatim BU-Schlüssel.
        "515F164AC1C77E70DB16364791800294" as pub tax_key: Text;
        /// Skonto stated on a EUR row.
        "2B94FD8C65B8EEC36A713536DEC9EFB7" as pub discount: inlineencodings::Currency<Euro>;
        /// Skonto stated on a row whose `currency` is not EUR, exactly as recorded.
        "8C25FD256EE79A44873EAC64AD884260" as pub recorded_discount: inlineencodings::R256BE;
        /// Export that supplied this booking.
        "8D9701357D7F02B4D1DC2C38D6AE276F" as pub batch: inlineencodings::GenId;
        /// Number of identical rows in the source export.
        "02D3ACED7BECD1A5143F55AFDB39DE6F" as pub source_rows: inlineencodings::I256BE;
    }
}

pub mod account {
    use super::*;

    attributes! {
        /// Verbatim account number (Konto, up to 9 digits).
        "7D233E1ADF5F2A5C75B09F65EC149B77" as pub number: Text;
        /// Client (Mandant) whose chart contains the account.
        "1D162855A0A550B19CBA8AC8E8380BCF" as pub client: inlineencodings::I256BE;
        /// Adviser (Berater) under whom the client's chart is kept.
        "2014BA5867B81552F591AA84025B21FC" as pub consultant: inlineencodings::I256BE;
    }
}

pub mod batch {
    use super::*;

    attributes! {
        /// Exporting adviser number from the header (field 11).
        "AD548C94EEE6E887B4B162020FDEE08E" as pub consultant: inlineencodings::I256BE;
        /// Client number from the header (field 12).
        "F96B28DE6058EEA0C292B2BEBD57D1A8" as pub client: inlineencodings::I256BE;
        /// Header marker: EXTF (third-party export) or DTVF (DATEV export).
        "A7B1B7FE8D2EA980D27834307EAAAED0" as pub marker: Text;
        /// Formatkategorie (field 3), e.g. 21 Buchungsstapel, 16 Debitoren/Kreditoren.
        "6D4B510EA6F60783D0E6D3FC2314F88A" as pub category: inlineencodings::U256BE;
        /// Verbatim Formatname (field 4).
        "C9DB1AD29EC83656487F636188C247B8" as pub format_name: Text;
        /// Formatversion (field 5).
        "890FDF939F5F5E32CE284E28E8FDF88E" as pub format_version: inlineencodings::U256BE;
        /// Verbatim "Erzeugt am" timestamp (field 6, YYYYMMDDHHMMSSFFF, no zone stated).
        "EF02103508B9FE407853AC5C06D30A9C" as pub created_at: Text;
        /// WJ-Beginn (field 13).
        "A58A8633429BAA89810465A2F5E24F33" as pub fiscal_year_start: CivilDay;
        /// Sachkontenlänge (field 14).
        "45B1CDD1B2B29774F18995EB47CCAD0D" as pub account_length: inlineencodings::U256BE;
        /// Datum von (field 15), stated by booking exports.
        "4FFAE47D66AFE0A48295FE75013B5768" as pub period_from: CivilDay;
        /// Datum bis (field 16), stated by booking exports.
        "42D4E3F66C10684849F037D442E89464" as pub period_to: CivilDay;
        /// Header WKZ (field 22).
        "7237B8712EC974642BB5A3F11BF6E249" as pub currency: Text;
    }
}

pub mod party {
    use super::*;

    attributes! {
        /// Export that supplied this row.
        "39F6F8170760FFA50B1D80818B85FA76" as pub batch: inlineencodings::GenId;
        /// Personenkonto this row describes (field 1).
        "20F72E80176EA8F79A678C2AAAE792D7" as pub account: inlineencodings::GenId;
        /// Name (Adressatentyp Unternehmen), field 2.
        "5BCAA06FC08E088178EAE4EC41DCF9BF" as pub company_name: Text;
        /// Unternehmensgegenstand, field 3.
        "526D5CA61FBE225CD61B40CD5561A8D1" as pub business_purpose: Text;
        /// Name (Adressatentyp natürl. Person), field 4.
        "0EEAE7F60403BD1D3F016491D67C2939" as pub person_name: Text;
        /// Vorname (Adressatentyp natürl. Person), field 5.
        "2131CE84B959F2101A41601B9922E586" as pub person_first_name: Text;
        /// Name (Adressatentyp keine Angabe), field 6.
        "2CF29053C314DAF79F4FA74B55D63E66" as pub unspecified_name: Text;
        /// Verbatim Adressatentyp code (field 7): 0 none, 1 person, 2 company.
        "3158330CCB72D1F53CA90E93511AD074" as pub addressee_type: Text;
        /// Kurzbezeichnung, field 8.
        "773708D9A4511566A75BC847C4B644CC" as pub short_name: Text;
        /// EU-Land (field 9) and EU-UStID (field 10), joined as one VAT id.
        "9604A4012064918F4896669E5F1A2064" as pub eu_vat_id: Text;
        /// Number of identical rows in the source export.
        "5F7A7BCFDC6E33CB4DE343A23DF5CFE2" as pub source_rows: inlineencodings::I256BE;
    }
}
